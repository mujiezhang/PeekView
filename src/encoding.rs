// Text encoding detection and decoding with priority on UTF-8, UTF-8 BOM,
// UTF-16, and common Chinese encodings (GB18030 / GBK / Big5).

use chardetng::{EncodingDetector, Iso2022JpDetection, Utf8Detection};
use encoding_rs::{Encoding, GB18030, UTF_8, UTF_16BE, UTF_16LE};
use std::borrow::Cow;

#[derive(Clone, Copy, Debug)]
pub struct DetectedEncoding {
    pub encoding: &'static Encoding,
    pub bom_len: usize,
    pub label: &'static str,
}

impl DetectedEncoding {
    /// Detect encoding from the leading bytes of a file (reads at most 64 KiB).
    pub fn detect(bytes: &[u8]) -> Self {
        if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
            return Self {
                encoding: UTF_8,
                bom_len: 3,
                label: "UTF-8 BOM",
            };
        }
        if bytes.starts_with(&[0xFF, 0xFE]) {
            return Self {
                encoding: UTF_16LE,
                bom_len: 2,
                label: "UTF-16 LE",
            };
        }
        if bytes.starts_with(&[0xFE, 0xFF]) {
            return Self {
                encoding: UTF_16BE,
                bom_len: 2,
                label: "UTF-16 BE",
            };
        }

        let sample_len = bytes.len().min(65536);
        let sample = &bytes[..sample_len];

        // Trim incomplete trailing UTF-8 sequence at the 64 KiB boundary before testing.
        let utf8_ok = match std::str::from_utf8(sample) {
            Ok(_) => true,
            Err(e) => e.error_len().is_none() && e.valid_up_to() + 4 >= sample.len(),
        };
        if utf8_ok {
            return Self {
                encoding: UTF_8,
                bom_len: 0,
                label: "UTF-8",
            };
        }

        // Fall back to chardetng with Chinese TLD bias so GBK/GB18030 files detect reliably.
        let mut detector = EncodingDetector::new(Iso2022JpDetection::Deny);
        detector.feed(sample, bytes.len() <= sample_len);
        let enc = detector.guess(Some(b"cn"), Utf8Detection::Allow);

        // Prefer GB18030 over GBK (strict superset covering GBK + extra Chinese chars).
        let (final_enc, label) = if enc == encoding_rs::GBK || enc == GB18030 {
            (GB18030, "GB18030/GBK")
        } else if enc == encoding_rs::BIG5 {
            (enc, "Big5")
        } else if enc == UTF_16LE {
            (UTF_16LE, "UTF-16 LE")
        } else if enc == UTF_16BE {
            (UTF_16BE, "UTF-16 BE")
        } else if enc == encoding_rs::SHIFT_JIS {
            (enc, "Shift-JIS")
        } else if enc == encoding_rs::EUC_KR {
            (enc, "EUC-KR")
        } else {
            (enc, enc.name())
        };

        Self {
            encoding: final_enc,
            bom_len: 0,
            label,
        }
    }

    /// Decode a raw byte slice (e.g., a single line or cell) into a UTF-8 string.
    #[inline]
    pub fn decode_slice<'a>(&self, raw: &'a [u8]) -> Cow<'a, str> {
        if self.encoding == UTF_8 {
            String::from_utf8_lossy(raw)
        } else {
            let (cow, _) = self.encoding.decode_without_bom_handling(raw);
            cow
        }
    }

    /// Decode a complete document slice, automatically stripping any detected BOM.
    pub fn decode_full<'a>(&self, raw: &'a [u8]) -> Cow<'a, str> {
        let body = if raw.len() >= self.bom_len {
            &raw[self.bom_len..]
        } else {
            raw
        };
        self.decode_slice(body)
    }

    /// True when the encoding uses 2-byte code units (UTF-16), which cannot be split on single 0x0A bytes.
    #[inline]
    pub fn is_utf16(&self) -> bool {
        self.encoding == UTF_16LE || self.encoding == UTF_16BE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_utf8_bom_and_plain_utf8_chinese() {
        let with_bom = b"\xEF\xBB\xBF\xE4\xB8\xAD\xE6\x96\x87\xE6\xB5\x8B\xE8\xAF\x95";
        let det = DetectedEncoding::detect(with_bom);
        assert_eq!(det.label, "UTF-8 BOM");
        assert_eq!(det.decode_full(with_bom), "中文测试");

        let plain = "科研图表与基因组数据 analysis 2026".as_bytes();
        let det2 = DetectedEncoding::detect(plain);
        assert_eq!(det2.label, "UTF-8");
        assert_eq!(det2.decode_full(plain), "科研图表与基因组数据 analysis 2026");
    }

    #[test]
    fn detects_gb18030_chinese() {
        let sample = "单细胞转录组测序数据分析报告：差异表达基因与富集通路结果统计表。";
        let (encoded, _, _) = encoding_rs::GB18030.encode(sample);
        let det = DetectedEncoding::detect(&encoded);
        assert_eq!(det.label, "GB18030/GBK");
        assert_eq!(det.decode_full(&encoded), sample);
    }
}
