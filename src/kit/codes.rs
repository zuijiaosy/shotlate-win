//! Local barcode detection. The scanner receives pixels, never a URL or file name.
use tiny_skia::Pixmap;

pub fn scan(images: Vec<Pixmap>) -> Result<Vec<String>, String> {
    let mut found = Vec::new();
    for image in images {
        let luma = image.data().chunks_exact(4).map(|p| ((77 * p[0] as u32 + 150 * p[1] as u32 + 29 * p[2] as u32) >> 8) as u8).collect();
        let codes = match rxing::helpers::detect_multiple_in_luma(luma, image.width(), image.height()) {
            Ok(codes) => codes,
            Err(rxing::Exceptions::NotFoundException(_)) => continue,
            Err(_) => return Err("无法解析屏幕上的条码，请放大后重试".into()),
        };
        for code in codes {
            let text = code.getText().trim();
            if !text.is_empty() && !text.contains('\0') && !found.iter().any(|v| v == text) {
                found.push(text.to_owned());
            }
        }
    }
    Ok(found)
}

/// Never pass executable paths or custom schemes from a scanned code to the shell.
pub fn web_link(text: &str) -> bool {
    let Ok(uri) = text.parse::<ureq::http::Uri>() else { return false };
    matches!(uri.scheme_str(), Some("http" | "https"))
        && uri.host().is_some_and(|h| !h.is_empty())
        && !text.contains(['\\', '"'])
        && !text.chars().any(|c| c.is_control() || c.is_whitespace())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qr_and_barcode_across_screens() {
        let qr = Pixmap::decode_png(include_bytes!("../../tests/data/qr.png")).unwrap();
        let bar = Pixmap::decode_png(include_bytes!("../../tests/data/barcode.png")).unwrap();
        assert_eq!(scan(vec![qr.clone(), qr, bar]).unwrap(), ["Shotlate screen scan", "SHOTLATE123"]);
        assert!(scan(vec![Pixmap::new(240, 200).unwrap()]).unwrap().is_empty());
    }

    #[test]
    fn only_offer_web_links() {
        assert!(web_link("https://example.com/abc?x=1"));
        for value in ["file:///c:/foo", "mailto:foo", "javascript:test()", "https://", "https://a/\nfoo", "C:\\foo", "//share/file"] {
            assert!(!web_link(value));
        }
    }
}
