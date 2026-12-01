//! 零堆分配单遍词法与文本统计：
//! - 多语言功能词密度（jusText, Pomikálek 2011，EN/DE/FR/ES/IT/PT/NL/PL/TR/ID/VI/RU/AR/CJK）；
//!   拉丁停用词编译期打包为 1024 槽 u64 开放寻址表（O(1) 单字比较，零分支跳转链）；
//! - 5 类字符 Shannon 熵（复用 Padé `fast_ln` 零 libm `log2`）、标点/数字/大写/符号比例；
//! - Aho-Corasick 自动 SIMD (Teddy) 预筛单遍匹配跨站点非正文标题与 Cookie/版权声明；
//! - 256-bit 栈上 `AnchorBloom`（带 SplitMix64 雪崩混合）与 64-bit 词型多样性 `ttr_64`。

use super::lex_dict::{is_cjk, is_cjk_stopchar, is_latin_stopword_bytes, is_non_latin_stopword};
pub(crate) use super::lex_dict::{is_cookie_or_legal_text, is_noise_heading_text};
use super::structure::fast_ln;

/// 64-bit FNV-1a 哈希器（页内结构/重复计数用，非加密场景）。
#[derive(Clone, Copy)]
pub(crate) struct Fnv64(u64);

impl Fnv64 {
    pub(crate) const fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    #[inline(always)]
    pub(crate) fn write_byte(&mut self, b: u8) {
        self.0 ^= u64::from(b);
        self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
    }

    #[inline]
    pub(crate) fn write_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write_byte(b);
        }
    }

    #[inline]
    pub(crate) fn write_u16(&mut self, v: u16) {
        self.write_bytes(&v.to_le_bytes());
    }

    #[inline]
    pub(crate) fn write_u32(&mut self, v: u32) {
        self.write_bytes(&v.to_le_bytes());
    }

    #[inline]
    pub(crate) fn finish(self) -> u64 {
        self.0
    }
}

#[inline(always)]
fn avalanche64(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// 零堆分配 256-bit 栈上 Bloom 主题锚点签名（Page-Anchor BM25/PMI 话题凝聚度）。
#[derive(Clone, Copy, Default)]
pub(crate) struct AnchorBloom {
    bits: [u64; 4],
    count: u16,
}

impl AnchorBloom {
    #[inline]
    fn insert_hash(&mut self, h: u64) {
        let m = avalanche64(h);
        let b1 = (m as usize) & 255;
        let b2 = ((m >> 16) as usize) & 255;
        self.bits[b1 >> 6] |= 1u64 << (b1 & 63);
        self.bits[b2 >> 6] |= 1u64 << (b2 & 63);
        self.count = self.count.saturating_add(1);
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.count == 0
    }

    #[inline]
    pub(crate) fn contains_hash(&self, h: u64) -> bool {
        if self.count == 0 {
            return false;
        }
        let m = avalanche64(h);
        let b1 = (m as usize) & 255;
        let b2 = ((m >> 16) as usize) & 255;
        ((self.bits[b1 >> 6] >> (b1 & 63)) & 1 != 0) && ((self.bits[b2 >> 6] >> (b2 & 63)) & 1 != 0)
    }

    /// 从页面标题与摘要文本构建 256-bit 内容词 Bloom 签名（零堆分配）。
    pub(crate) fn from_texts(title: Option<&str>, desc: Option<&str>) -> Self {
        let mut bloom = Self::default();
        for text in [title, desc].into_iter().flatten() {
            bloom.ingest(text);
        }
        bloom
    }

    fn ingest(&mut self, text: &str) {
        let mut buf = [0u8; 24];
        let mut wlen = 0usize;
        let mut ascii_word = true;
        let mut wh = Fnv64::new();
        let mut non_ascii_buf = [0u8; 32];
        let mut non_ascii_len = 0usize;

        let flush = |bloom: &mut Self,
                     buf: &[u8; 24],
                     wlen: &mut usize,
                     ascii_word: &mut bool,
                     wh: &mut Fnv64,
                     na_buf: &[u8; 32],
                     na_len: &mut usize| {
            if *wlen > 0 {
                if *ascii_word {
                    if *wlen >= 3 && !(*wlen <= 6 && is_latin_stopword_bytes(&buf[..*wlen])) {
                        bloom.insert_hash(wh.finish());
                    }
                } else if *wlen >= 2 {
                    let is_stop = *na_len <= na_buf.len()
                        && std::str::from_utf8(&na_buf[..*na_len]).is_ok_and(is_non_latin_stopword);
                    if !is_stop {
                        bloom.insert_hash(wh.finish());
                    }
                }
                *wlen = 0;
                *ascii_word = true;
                *wh = Fnv64::new();
                *na_len = 0;
            }
        };

        for c in text.chars() {
            if is_cjk(c) {
                flush(
                    self,
                    &buf,
                    &mut wlen,
                    &mut ascii_word,
                    &mut wh,
                    &non_ascii_buf,
                    &mut non_ascii_len,
                );
                if !is_cjk_stopchar(c) {
                    let mut ch = Fnv64::new();
                    ch.write_u32(c as u32);
                    self.insert_hash(ch.finish());
                }
            } else if c.is_alphanumeric() {
                if c.is_ascii() {
                    let lb = (c as u8).to_ascii_lowercase();
                    if wlen < buf.len() {
                        buf[wlen] = lb;
                        wh.write_byte(lb);
                    }
                    if !ascii_word {
                        if non_ascii_len < non_ascii_buf.len() {
                            non_ascii_buf[non_ascii_len] = lb;
                            non_ascii_len += 1;
                        } else {
                            non_ascii_len = non_ascii_buf.len() + 1;
                        }
                    }
                    wlen += 1;
                } else {
                    if ascii_word && wlen > 0 {
                        // 词内首次由 ASCII 转入非 ASCII：把已有 ASCII 前缀同步到 `non_ascii_buf`，
                        // 防止混合词如 `"aи"` 被截成 `"и"` 误判为俄语停用词。
                        let copy_n = wlen.min(buf.len());
                        if wlen <= non_ascii_buf.len() && copy_n == wlen {
                            non_ascii_buf[..copy_n].copy_from_slice(&buf[..copy_n]);
                            non_ascii_len = copy_n;
                        } else {
                            non_ascii_len = non_ascii_buf.len() + 1;
                        }
                    }
                    ascii_word = false;
                    wlen += 1;
                    for lc in c.to_lowercase() {
                        wh.write_u32(lc as u32);
                        let mut tmp = [0u8; 4];
                        let s = lc.encode_utf8(&mut tmp);
                        if non_ascii_len + s.len() <= non_ascii_buf.len() {
                            non_ascii_buf[non_ascii_len..non_ascii_len + s.len()]
                                .copy_from_slice(s.as_bytes());
                            non_ascii_len += s.len();
                        } else {
                            non_ascii_len = non_ascii_buf.len() + 1;
                        }
                    }
                }
            } else {
                flush(
                    self,
                    &buf,
                    &mut wlen,
                    &mut ascii_word,
                    &mut wh,
                    &non_ascii_buf,
                    &mut non_ascii_len,
                );
            }
        }
        flush(
            self,
            &buf,
            &mut wlen,
            &mut ascii_word,
            &mut wh,
            &non_ascii_buf,
            &mut non_ascii_len,
        );
    }
}

/// ASCII 字节词法分类表：单次查表替代 5 级分支链（与 `char::is_whitespace` 一致含 0x0b）。
const LEX_OTHER: u8 = 0;
const LEX_WS: u8 = 1;
const LEX_LOWER: u8 = 2;
const LEX_UPPER: u8 = 3;
const LEX_DIGIT: u8 = 4;
const LEX_PUNCT: u8 = 5;
const LEX_COLON: u8 = 6;
const LEX_DOLLAR: u8 = 7;
const LEX_SYM: u8 = 8;

static ASCII_LEX_CLASS: [u8; 256] = {
    let mut t = [LEX_OTHER; 256];
    t[b' ' as usize] = LEX_WS;
    t[b'\t' as usize] = LEX_WS;
    t[b'\n' as usize] = LEX_WS;
    t[0x0b] = LEX_WS;
    t[0x0c] = LEX_WS;
    t[b'\r' as usize] = LEX_WS;
    let mut c = b'a';
    while c <= b'z' {
        t[c as usize] = LEX_LOWER;
        c += 1;
    }
    let mut c = b'A';
    while c <= b'Z' {
        t[c as usize] = LEX_UPPER;
        c += 1;
    }
    let mut c = b'0';
    while c <= b'9' {
        t[c as usize] = LEX_DIGIT;
        c += 1;
    }
    t[b',' as usize] = LEX_PUNCT;
    t[b'.' as usize] = LEX_PUNCT;
    t[b'!' as usize] = LEX_PUNCT;
    t[b'?' as usize] = LEX_PUNCT;
    t[b';' as usize] = LEX_PUNCT;
    t[b':' as usize] = LEX_COLON;
    t[b'$' as usize] = LEX_DOLLAR;
    t[b'%' as usize] = LEX_SYM;
    t[b'|' as usize] = LEX_SYM;
    t
};

/// 字符类别统计与 5 类字符 Shannon 熵（bits）。
#[derive(Clone, Copy, Default)]
pub(crate) struct CharStats {
    pub punct_cnt: f32,
    pub ends_sent: f32,
    pub starts_upper: f32,
    pub digit_ratio: f32,
    pub upper_ratio: f32,
    pub sym_ratio: f32,
    pub entropy: f32,
}

/// 单遍扫描得到的完整块文本统计（融合页面锚点话题重合、64-bit 词汇多样性、价格/键值微结构）。
#[derive(Clone, Copy, Default)]
pub(crate) struct BlockTextStats {
    pub text_bytes: u32,
    pub words: u32,
    pub stops: u32,
    pub avg_wlen: f32,
    pub cstats: CharStats,
    pub short_hash: Option<u64>,
    pub anchor_hits: u32,
    pub content_words: u32,
    pub ttr_64: f32,
    pub has_price_or_unit: bool,
    pub is_kv_pair: bool,
}

/// 仅数链接文本词数（ASCII 查表快速路径，零堆分配）。
pub(crate) fn count_words_only(text: &str) -> u32 {
    if text.is_ascii() {
        let mut words = 0u32;
        let mut in_word = false;
        for &b in text.as_bytes() {
            let cls = ASCII_LEX_CLASS[b as usize];
            if (LEX_LOWER..=LEX_DIGIT).contains(&cls) {
                if !in_word {
                    words += 1;
                    in_word = true;
                }
            } else {
                in_word = false;
            }
        }
        return words;
    }
    let mut words = 0u32;
    let mut in_word = false;
    for c in text.chars() {
        if is_cjk(c) {
            words += 1;
            in_word = false;
        } else if c.is_alphanumeric() {
            if !in_word {
                words += 1;
                in_word = true;
            }
        } else {
            in_word = false;
        }
    }
    words
}

/// 单遍融合统计：同时完成规范字节数、词数/多语言停用词、页面锚点重合、64-bit 词汇多样性、价格/键值特征与短块哈希。
pub(crate) fn analyze_block_text(text: &str, anchor: &AnchorBloom) -> BlockTextStats {
    if text.is_ascii() {
        analyze_ascii(text.as_bytes(), anchor)
    } else {
        analyze_unicode(text, anchor)
    }
}

#[allow(clippy::too_many_arguments)]
fn finalize_stats(
    text_bytes: u32,
    words: u32,
    stops: u32,
    word_chars: u32,
    lower: u32,
    upper: u32,
    digit: u32,
    punct: u32,
    sym: u32,
    non_ascii: u32,
    total_non_ws: u32,
    starts_upper: bool,
    ends_sent: bool,
    hash: Fnv64,
    anchor_hits: u32,
    content_words: u32,
    ttr_mask: u64,
    has_currency: bool,
    has_colon_sep: bool,
) -> BlockTextStats {
    let avg_wlen = if words > 0 {
        word_chars as f32 / words as f32
    } else {
        0.0
    };
    let cstats = if total_non_ws == 0 {
        CharStats::default()
    } else {
        let inv_t = 1.0 / total_non_ws as f32;
        let alpha_ascii = (lower + upper).max(1) as f32;
        let mut entropy_nats = 0.0f32;
        for &cnt in &[lower, upper, digit, punct + sym, non_ascii] {
            if cnt > 0 && cnt < total_non_ws {
                let p = cnt as f32 * inv_t;
                entropy_nats -= p * fast_ln(p);
            }
        }
        CharStats {
            punct_cnt: punct as f32,
            ends_sent: f32::from(ends_sent),
            starts_upper: f32::from(starts_upper),
            digit_ratio: digit as f32 * inv_t,
            upper_ratio: upper as f32 / alpha_ascii,
            sym_ratio: sym as f32 * inv_t,
            entropy: entropy_nats * std::f32::consts::LOG2_E,
        }
    };
    let ttr_64 = if words == 0 {
        0.0
    } else {
        (ttr_mask.count_ones() as f32 / words.min(64) as f32).min(1.0)
    };
    BlockTextStats {
        text_bytes,
        words,
        stops,
        avg_wlen,
        cstats,
        short_hash: (text_bytes <= 80).then(|| hash.finish()),
        anchor_hits,
        content_words,
        ttr_64,
        has_price_or_unit: has_currency && digit > 0,
        is_kv_pair: has_colon_sep && (2..=18).contains(&words),
    }
}

fn analyze_ascii(bytes: &[u8], anchor: &AnchorBloom) -> BlockTextStats {
    let mut text_bytes = 0u32;
    let mut in_ws = true;
    let mut words = 0u32;
    let mut stops = 0u32;
    let mut word_chars = 0u32;
    let mut buf = [0u8; 24];
    let mut wlen = 0usize;
    let mut wh = Fnv64::new();

    let mut total_non_ws = 0u32;
    let mut lower = 0u32;
    let mut upper = 0u32;
    let mut digit = 0u32;
    let mut punct = 0u32;
    let mut sym = 0u32;
    let mut first_b = 0u8;
    let mut last_b = 0u8;
    let mut hash = Fnv64::new();
    let mut anchor_hits = 0u32;
    let mut content_words = 0u32;
    let mut ttr_mask = 0u64;
    let mut has_currency = false;
    let mut has_colon_sep = false;
    let check_anchor = !anchor.is_empty();

    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    fn flush_ascii_word(
        words: &mut u32,
        stops: &mut u32,
        word_chars: &mut u32,
        buf: &[u8; 24],
        wlen: &mut usize,
        wh: &mut Fnv64,
        ttr_mask: &mut u64,
        content_words: &mut u32,
        anchor_hits: &mut u32,
        check_anchor: bool,
        anchor: &AnchorBloom,
    ) {
        if *wlen > 0 {
            *words += 1;
            *word_chars += *wlen as u32;
            let h = wh.finish();
            *ttr_mask |= 1u64 << (h & 63);
            if *wlen <= 6 && is_latin_stopword_bytes(&buf[..*wlen]) {
                *stops += 1;
            } else if *wlen >= 3 {
                *content_words += 1;
                if check_anchor && anchor.contains_hash(h) {
                    *anchor_hits += 1;
                }
            }
            *wlen = 0;
            *wh = Fnv64::new();
        }
    }

    for (idx, &b) in bytes.iter().enumerate() {
        let cls = ASCII_LEX_CLASS[b as usize];
        if cls == LEX_WS {
            flush_ascii_word(
                &mut words,
                &mut stops,
                &mut word_chars,
                &buf,
                &mut wlen,
                &mut wh,
                &mut ttr_mask,
                &mut content_words,
                &mut anchor_hits,
                check_anchor,
                anchor,
            );
            in_ws = true;
            continue;
        }
        if in_ws {
            if total_non_ws > 0 {
                text_bytes += 1;
            } else {
                first_b = b;
            }
            in_ws = false;
        }
        text_bytes += 1;
        total_non_ws += 1;
        last_b = b;

        match cls {
            LEX_LOWER => {
                lower += 1;
                if wlen < buf.len() {
                    buf[wlen] = b;
                    wh.write_byte(b);
                }
                wlen += 1;
                if text_bytes <= 84 {
                    hash.write_byte(b);
                }
            }
            LEX_UPPER => {
                upper += 1;
                let lb = b + 32;
                if wlen < buf.len() {
                    buf[wlen] = lb;
                    wh.write_byte(lb);
                }
                wlen += 1;
                if text_bytes <= 84 {
                    hash.write_byte(lb);
                }
            }
            LEX_DIGIT => {
                digit += 1;
                if wlen < buf.len() {
                    buf[wlen] = b;
                    wh.write_byte(b);
                }
                wlen += 1;
                if text_bytes <= 84 {
                    hash.write_byte(b);
                }
            }
            _ => {
                flush_ascii_word(
                    &mut words,
                    &mut stops,
                    &mut word_chars,
                    &buf,
                    &mut wlen,
                    &mut wh,
                    &mut ttr_mask,
                    &mut content_words,
                    &mut anchor_hits,
                    check_anchor,
                    anchor,
                );
                match cls {
                    LEX_PUNCT => punct += 1,
                    LEX_COLON => {
                        punct += 1;
                        if words >= 1 && !bytes.get(idx + 1..idx + 3).is_some_and(|s| s == b"//") {
                            has_colon_sep = true;
                        }
                    }
                    LEX_DOLLAR => {
                        sym += 1;
                        has_currency = true;
                    }
                    LEX_SYM => sym += 1,
                    _ => {}
                }
            }
        }
    }
    flush_ascii_word(
        &mut words,
        &mut stops,
        &mut word_chars,
        &buf,
        &mut wlen,
        &mut wh,
        &mut ttr_mask,
        &mut content_words,
        &mut anchor_hits,
        check_anchor,
        anchor,
    );
    finalize_stats(
        text_bytes,
        words,
        stops,
        word_chars,
        lower,
        upper,
        digit,
        punct,
        sym,
        0,
        total_non_ws,
        first_b.is_ascii_uppercase(),
        matches!(last_b, b'.' | b'!' | b'?'),
        hash,
        anchor_hits,
        content_words,
        ttr_mask,
        has_currency,
        has_colon_sep,
    )
}

fn analyze_unicode(text: &str, anchor: &AnchorBloom) -> BlockTextStats {
    let mut text_bytes = 0u32;
    let mut in_ws = true;
    let mut words = 0u32;
    let mut stops = 0u32;
    let mut word_chars = 0u32;
    let mut buf = [0u8; 24];
    let mut wlen = 0usize;
    let mut ascii_word = true;
    let mut wh = Fnv64::new();
    let mut na_buf = [0u8; 32];
    let mut na_len = 0usize;

    let mut total_non_ws = 0u32;
    let mut lower = 0u32;
    let mut upper = 0u32;
    let mut digit = 0u32;
    let mut punct = 0u32;
    let mut sym = 0u32;
    let mut non_ascii = 0u32;
    let mut first_c = '\0';
    let mut last_c = '\0';
    let mut hash = Fnv64::new();
    let mut anchor_hits = 0u32;
    let mut content_words = 0u32;
    let mut ttr_mask = 0u64;
    let mut has_currency = false;
    let mut has_colon_sep = false;
    let check_anchor = !anchor.is_empty();

    #[allow(clippy::too_many_arguments)]
    let flush = |words: &mut u32,
                 stops: &mut u32,
                 word_chars: &mut u32,
                 buf: &[u8; 24],
                 wlen: &mut usize,
                 ascii_word: &mut bool,
                 wh: &mut Fnv64,
                 na_buf: &[u8; 32],
                 na_len: &mut usize,
                 ttr_mask: &mut u64,
                 content_words: &mut u32,
                 anchor_hits: &mut u32| {
        if *wlen > 0 {
            *words += 1;
            *word_chars += *wlen as u32;
            let h = wh.finish();
            *ttr_mask |= 1u64 << (h & 63);
            let is_stop = if *ascii_word {
                *wlen <= 6 && is_latin_stopword_bytes(&buf[..*wlen])
            } else {
                *na_len <= na_buf.len()
                    && std::str::from_utf8(&na_buf[..*na_len]).is_ok_and(is_non_latin_stopword)
            };
            if is_stop {
                *stops += 1;
            } else if (*ascii_word && *wlen >= 3) || (!*ascii_word && *wlen >= 2) {
                *content_words += 1;
                if check_anchor && anchor.contains_hash(h) {
                    *anchor_hits += 1;
                }
            }
            *wlen = 0;
            *ascii_word = true;
            *wh = Fnv64::new();
            *na_len = 0;
        }
    };

    for (bidx, c) in text.char_indices() {
        if c.is_whitespace() {
            flush(
                &mut words,
                &mut stops,
                &mut word_chars,
                &buf,
                &mut wlen,
                &mut ascii_word,
                &mut wh,
                &na_buf,
                &mut na_len,
                &mut ttr_mask,
                &mut content_words,
                &mut anchor_hits,
            );
            in_ws = true;
            continue;
        }
        if in_ws {
            if total_non_ws > 0 {
                text_bytes += 1;
            } else {
                first_c = c;
            }
            in_ws = false;
        }
        text_bytes += c.len_utf8() as u32;
        total_non_ws += 1;
        last_c = c;

        if c.is_ascii_lowercase() {
            lower += 1;
        } else if c.is_ascii_uppercase() {
            upper += 1;
        } else if c.is_ascii_digit() {
            digit += 1;
        } else if matches!(
            c,
            ',' | '.' | '!' | '?' | ';' | ':' | '，' | '。' | '！' | '？' | '；' | '：'
        ) {
            punct += 1;
            if matches!(c, ':' | '：')
                && (words >= 1 || wlen > 0)
                && !text[bidx + c.len_utf8()..].starts_with("//")
            {
                has_colon_sep = true;
            }
        } else if matches!(
            c,
            '$' | '€'
                | '£'
                | '¥'
                | '₹'
                | '%'
                | '|'
                | '·'
                | '•'
                | '›'
                | '»'
                | '©'
                | '®'
                | '™'
                | '★'
                | '☆'
        ) {
            sym += 1;
            if matches!(c, '$' | '€' | '£' | '¥' | '₹') {
                has_currency = true;
            }
        } else if !c.is_ascii() {
            non_ascii += 1;
        }

        if is_cjk(c) {
            flush(
                &mut words,
                &mut stops,
                &mut word_chars,
                &buf,
                &mut wlen,
                &mut ascii_word,
                &mut wh,
                &na_buf,
                &mut na_len,
                &mut ttr_mask,
                &mut content_words,
                &mut anchor_hits,
            );
            words += 1;
            word_chars += 1;
            let mut ch = Fnv64::new();
            ch.write_u32(c as u32);
            let h = ch.finish();
            ttr_mask |= 1u64 << (h & 63);
            if is_cjk_stopchar(c) {
                stops += 1;
            } else {
                content_words += 1;
                if check_anchor && anchor.contains_hash(h) {
                    anchor_hits += 1;
                }
            }
            if text_bytes <= 84 {
                hash.write_u32(c as u32);
            }
        } else if c.is_alphanumeric() {
            if c.is_ascii() {
                let lb = (c as u8).to_ascii_lowercase();
                if wlen < buf.len() {
                    buf[wlen] = lb;
                    wh.write_byte(lb);
                }
                if !ascii_word {
                    if na_len < na_buf.len() {
                        na_buf[na_len] = lb;
                        na_len += 1;
                    } else {
                        na_len = na_buf.len() + 1;
                    }
                }
                wlen += 1;
                if text_bytes <= 84 {
                    hash.write_byte(lb);
                }
            } else {
                if ascii_word && wlen > 0 {
                    let copy_n = wlen.min(buf.len());
                    if wlen <= na_buf.len() && copy_n == wlen {
                        na_buf[..copy_n].copy_from_slice(&buf[..copy_n]);
                        na_len = copy_n;
                    } else {
                        na_len = na_buf.len() + 1;
                    }
                }
                ascii_word = false;
                wlen += 1;
                for lc in c.to_lowercase() {
                    wh.write_u32(lc as u32);
                    let mut tmp = [0u8; 4];
                    let s = lc.encode_utf8(&mut tmp);
                    if na_len + s.len() <= na_buf.len() {
                        na_buf[na_len..na_len + s.len()].copy_from_slice(s.as_bytes());
                        na_len += s.len();
                    } else {
                        na_len = na_buf.len() + 1;
                    }
                    if text_bytes <= 84 {
                        hash.write_u32(lc as u32);
                    }
                }
            }
        } else {
            flush(
                &mut words,
                &mut stops,
                &mut word_chars,
                &buf,
                &mut wlen,
                &mut ascii_word,
                &mut wh,
                &na_buf,
                &mut na_len,
                &mut ttr_mask,
                &mut content_words,
                &mut anchor_hits,
            );
        }
    }
    flush(
        &mut words,
        &mut stops,
        &mut word_chars,
        &buf,
        &mut wlen,
        &mut ascii_word,
        &mut wh,
        &na_buf,
        &mut na_len,
        &mut ttr_mask,
        &mut content_words,
        &mut anchor_hits,
    );
    finalize_stats(
        text_bytes,
        words,
        stops,
        word_chars,
        lower,
        upper,
        digit,
        punct,
        sym,
        non_ascii,
        total_non_ws,
        first_c.is_uppercase(),
        matches!(last_c, '.' | '!' | '?' | '。' | '！' | '？'),
        hash,
        anchor_hits,
        content_words,
        ttr_mask,
        has_currency,
        has_colon_sep,
    )
}
