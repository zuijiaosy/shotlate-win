//! Free translation services. Requests are deliberately independent of the user's LLM credentials.
use super::translator::{Item, TranslationConfig, TranslationError as Error};
use serde_json::{Value, json};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use ureq::{Agent, ResponseExt};

type Result<T> = std::result::Result<T, Error>;

fn client(timeout: Duration) -> Agent {
    Agent::config_builder()
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36")
        .tls_config(super::http::tls())
        .timeout_global(Some(timeout))
        .http_status_as_error(false)
        .build()
        .into()
}

fn network(e: ureq::Error) -> Error {
    Error::Network(e.to_string())
}

fn response_body(response: ureq::http::Response<ureq::Body>) -> Result<ureq::Body> {
    if !response.status().is_success() {
        return Err(Error::Service(format!("HTTP {}", response.status().as_u16())));
    }
    Ok(response.into_body())
}

fn language(target: &str, bing: bool) -> &'static str {
    match target {
        "English" => "en",
        "日本語" => "ja",
        "한국어" => "ko",
        "繁體中文" if bing => "zh-Hant",
        "繁體中文" => "zh-TW",
        _ if bing => "zh-Hans",
        _ => "zh-CN",
    }
}

fn parse_google(root: &Value, count: usize) -> Result<Vec<String>> {
    let rows = root.as_array().filter(|r| r.len() == count).ok_or_else(|| Error::BadResponse("谷歌译文数量与原文不一致".into()))?;
    rows.iter()
        .map(|row| row.as_str().or_else(|| row[0].as_str()).map(str::to_owned).ok_or_else(|| Error::BadResponse("谷歌译文不是文本".into())))
        .collect()
}

pub fn google(items: &[Item], config: &TranslationConfig) -> Result<Vec<String>> {
    let target = language(&config.target_language, false);
    let resp = client(config.timeout)
        .post(format!("https://clients5.google.com/translate_a/t?client=dict-chrome-ex&sl=auto&tl={target}"))
        .send_form(items.iter().map(|item| ("q", &item.text)))
        .map_err(network)?;
    parse_google(&response_body(resp)?.read_json().map_err(network)?, items.len())
}

/// A malformed batch must not shift the remaining paragraphs into the wrong boxes.
fn individually(items: &[Item], send: impl Fn(&Item) -> Result<String> + Sync) -> Result<Vec<String>> {
    let mut results = Vec::with_capacity(items.len());
    for group in items.chunks(4) {
        std::thread::scope(|scope| {
            let requests = group.iter().map(|item| scope.spawn(|| send(item))).collect::<Vec<_>>();
            for request in requests {
                results.push(request.join().map_err(|_| Error::Service("翻译任务异常".into()))??);
            }
            Ok::<_, Error>(())
        })?;
    }
    Ok(results)
}

fn prompt(items: &[Item], target: &str) -> String {
    let language = match target {
        "English" => "英语",
        "한국어" => "韩语",
        "日本語" => "日语",
        "繁體中文" => "繁体中文",
        _ => "简体中文",
    };
    if let [item] = items {
        return format!("请将以下文本翻译为{language}，直接输出翻译结果，不要进行任何解释。\n\n{}", item.text);
    }
    let fields = items.iter().enumerate().map(|(i, item)| format!("\"{i}\": {}", json!(item.text))).collect::<Vec<_>>().join(", ");
    format!(
        "请将以下文本翻译成{language}，并且严格遵循所有约束要求。\n\n【源文】\n{{{fields}}}\n\n【约束要求】\n1. 【注意】严格保留合法 JSON 语法格式，仅翻译 value 文本\n\n请以相同的 JSON 格式输出翻译结果，key 保持不变，value 为对应译文。只输出 JSON，不要有任何额外说明。"
    )
}

fn parse_batch(content: &str, count: usize) -> Option<Vec<String>> {
    let text = if content.starts_with("```") { content.split_once('\n')?.1.rsplit_once("```")?.0 } else { content };
    let object = serde_json::from_str::<serde_json::Map<String, Value>>(text).ok()?;
    Some((0..count).map(|i| object.get(&i.to_string()).and_then(Value::as_str).unwrap_or("").to_owned()).collect())
}

pub fn bilibili(items: &[Item], config: &TranslationConfig) -> Result<Vec<String>> {
    let agent = client(config.timeout.max(Duration::from_secs(45)));
    let send = |batch: &[Item]| -> Result<String> {
        let body = json!({
            "model":"Index-Translate-35B-A3B",
            "messages":[{"role":"user", "content":prompt(batch, &config.target_language)}],
            "temperature":0, "max_tokens":8192, "stream":false,
            "chat_template_kwargs":{"enable_thinking":false}
        });
        let resp = agent
            .post("https://index-translate.bilibili.com/v1/chat/completions")
            .header("User-Agent", "Shotlate")
            .send_json(&body)
            .map_err(network)?;
        let root: Value = response_body(resp)?.read_json().map_err(network)?;
        let content = root["choices"][0]["message"]["content"].as_str().ok_or_else(|| Error::BadResponse("B站 Index 未返回译文".into()))?;
        Ok(content.rsplit("</think>").next().unwrap_or("").trim().to_owned())
    };
    if items.len() == 1 {
        return Ok(vec![send(items)?]);
    }
    let reply = send(items)?;
    if let Some(translations) = parse_batch(&reply, items.len()) {
        return Ok(translations);
    }
    individually(items, |item| send(std::slice::from_ref(item)))
}

#[derive(Clone)]
struct BingSession {
    host: String,
    ig: String,
    iid: String,
    key: String,
    token: String,
    expires: Instant,
}

fn parse_bing_page(page: &str, host: &str) -> Option<BingSession> {
    if !matches!(host, "www.bing.com" | "cn.bing.com" | "bing.com") {
        return None;
    }
    let ig = page.split_once("IG:\"")?.1.split_once('"')?.0;
    let iid = page.split_once("data-iid=\"")?.1.split_once('"')?.0;
    if ig.is_empty()
        || !ig.bytes().all(|b| b.is_ascii_hexdigit())
        || iid.is_empty()
        || !iid.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return None;
    }
    let fields = page.split_once("params_AbusePreventionHelper")?.1.split_once('[')?.1.split_once(']')?.0;
    let mut parts = fields.split(',').map(str::trim);
    let key = parts.next()?.parse::<u64>().ok()?.to_string();
    let token: String = serde_json::from_str(parts.next()?).ok()?;
    let ttl = parts.next()?.parse::<u64>().ok()?.saturating_sub(60_000).min(3_600_000);
    Some(BingSession {
        host: host.into(),
        ig: ig.into(),
        iid: iid.into(),
        key,
        token,
        expires: Instant::now() + Duration::from_millis(ttl),
    })
}

fn bing_session(agent: &Agent, refresh: bool) -> Result<BingSession> {
    static SESSION: Mutex<Option<BingSession>> = Mutex::new(None);
    let mut cache = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(session) = cache.as_ref().filter(|s| !refresh && s.expires > Instant::now()) {
        return Ok(session.clone());
    }
    let resp = agent.get("https://www.bing.com/translator").call().map_err(network)?;
    let host = resp.get_uri().host().unwrap_or_default().to_owned();
    let page = response_body(resp)?.read_to_string().map_err(network)?;
    let session = parse_bing_page(&page, &host).ok_or_else(|| Error::Service("无法取得必应翻译会话".into()))?;
    *cache = Some(session.clone());
    Ok(session)
}

pub fn bing(items: &[Item], config: &TranslationConfig) -> Result<Vec<String>> {
    let agent = client(config.timeout);
    let target = language(&config.target_language, true);
    let send = |text: &str| -> Result<String> {
        for attempt in 0..3 {
            let s = bing_session(&agent, attempt == 1)?;
            let resp = agent
                .post(format!("https://{}/ttranslatev3?isVertical=1&IG={}&IID={}.1", s.host, s.ig, s.iid))
                .header("Content-Type", "application/x-www-form-urlencoded;charset=UTF-8")
                .header("Referer", format!("https://{}/translator", s.host))
                .send_form([("fromLang", "auto-detect"), ("to", target), ("text", text), ("token", &s.token), ("key", &s.key)])
                .map_err(network)?;
            if resp.status().as_u16() == 401 {
                continue;
            }
            let bytes = response_body(resp)?.read_to_vec().map_err(network)?;
            if bytes.is_empty() {
                continue;
            }
            let root = serde_json::from_slice::<Value>(&bytes).map_err(|_| Error::BadResponse("必应没有返回 JSON".into()))?;
            if root.is_object() {
                match root["statusCode"].as_u64() {
                    Some(205 | 401) => continue,
                    Some(n) => return Err(Error::Service(format!("必应返回错误 {n}"))),
                    None => return Err(Error::BadResponse("必应未返回译文".into())),
                }
            }
            return root[0]["translations"][0]["text"]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| Error::BadResponse("必应未返回译文".into()));
        }
        Err(Error::Service("必应翻译会话失效".into()))
    };
    let joined = items.iter().map(|i| i.text.replace(['\n', '\r'], " ")).collect::<Vec<_>>().join("\n");
    let reply = send(&joined)?;
    let lines: Vec<_> = reply.lines().map(str::to_owned).collect();
    if lines.len() == items.len() {
        return Ok(lines);
    }
    individually(items, |i| send(&i.text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn individual_fallback_keeps_input_order() {
        let items = (0..9).map(|id| Item { id, text: format!("word {id}") }).collect::<Vec<_>>();
        let result = individually(&items, |i| Ok(i.text.clone())).unwrap();
        assert_eq!(result, items.iter().map(|i| i.text.clone()).collect::<Vec<_>>());
        assert!(individually(&items, |_| Err(Error::Service("offline".into()))).is_err());
    }

    #[test]
    fn free_service_formats() {
        assert_eq!(parse_google(&json!([["一", "en"], "二"]), 2).unwrap(), ["一", "二"]);
        assert!(parse_google(&json!([["一", "en"]]), 2).is_err());
        assert_eq!(parse_batch("```json\n{\"1\":\"后\",\"0\":\"前\"}\n```", 3).unwrap(), ["前", "后", ""]);
        assert!(parse_batch("text", 1).is_none());
        let page = r#"IG:"AB12" data-iid="translator.1" params_AbusePreventionHelper = [123,"sample",3600000,true]"#;
        assert!(parse_bing_page(page, "invalid.test").is_none());
        let s = parse_bing_page(page, "cn.bing.com").unwrap();
        assert_eq!((s.iid.as_str(), s.ig.as_str()), ("translator.1", "AB12"));
        assert_eq!(language("繁體中文", true), "zh-Hant");
        assert_eq!(language("繁體中文", false), "zh-TW");
    }
}
