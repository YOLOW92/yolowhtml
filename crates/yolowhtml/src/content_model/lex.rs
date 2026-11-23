//! 零堆分配单遍词法与文本统计：
//! - 多语言功能词密度（jusText, Pomikálek 2011，EN/DE/FR/ES/IT/PT/NL/CJK）；
//! - 5 类字符 Shannon 熵、标点/数字/大写/符号比例；
//! - Aho-Corasick DFA 单遍匹配跨站点非正文标题与 Cookie/版权声明；
//! - FNV-1a 快速哈希（重复短块计数与 DEPTA 兄弟签名）。

use std::sync::LazyLock;

use aho_corasick::{AhoCorasick, AhoCorasickBuilder, AhoCorasickKind};

/// 64-bit FNV-1a 哈希器（页内结构/重复计数用，非加密场景，比 SipHash 快数倍）。
#[derive(Clone, Copy)]
pub(crate) struct Fnv64(u64);

impl Fnv64 {
    pub(crate) const fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    #[inline]
    pub(crate) fn write_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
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

static NOISE_HEADING_AC: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasickBuilder::new()
        .ascii_case_insensitive(true)
        .kind(Some(AhoCorasickKind::DFA))
        .build([
            "related",
            "recommended",
            "similar",
            "also viewed",
            "also bought",
            "also like",
            "you may also",
            "you might also",
            "more from",
            "more stories",
            "more articles",
            "more news",
            "most popular",
            "trending",
            "sponsored",
            "advertisement",
            "newsletter",
            "subscribe",
            "sign up",
            "cookie",
            "follow us",
            "leave a reply",
            "leave a comment",
            "comments",
            "share this",
            "about the author",
            "quick links",
            "customer service",
            "recently viewed",
            "people also",
            "customers also",
            "shop similar",
            "相关推荐",
            "相关文章",
            "热门文章",
            "猜你喜欢",
            "发表评论",
            "热门推荐",
        ])
        .expect("noise heading AC")
});

static COOKIE_LEGAL_AC: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasickBuilder::new()
        .ascii_case_insensitive(true)
        .kind(Some(AhoCorasickKind::DFA))
        .build([
            "we use cookies",
            "uses cookies",
            "cookie policy",
            "cookie notice",
            "cookie preferences",
            "accept all cookies",
            "manage cookies",
            "privacy preferences",
            "all rights reserved",
            "terms of service",
            "terms of use",
            "privacy policy",
            "do not sell my personal",
            "your privacy choices",
        ])
        .expect("cookie legal AC")
});

/// 跨站点通用的非正文小节标题线索（单遍 DFA，零堆分配）。
#[inline]
pub(crate) fn is_noise_heading_text(s: &str) -> bool {
    let trimmed = s.trim();
    if trimmed.is_empty() || trimmed.len() > 90 {
        return false;
    }
    NOISE_HEADING_AC.is_match(trimmed)
}

/// 跨站点通用的 Cookie 横幅 / 版权声明文本线索（单遍 DFA，零堆分配）。
#[inline]
pub(crate) fn is_cookie_or_legal_text(s: &str) -> bool {
    if s.len() < 12 || s.len() > 800 {
        return false;
    }
    COOKIE_LEGAL_AC.is_match(s)
}

/// 多语言高频功能词（jusText Pomikálek 2011 思路，覆盖 EN/DE/FR/ES/IT/PT/NL ASCII 小写词，免 UTF-8 校验）。
#[inline]
fn is_latin_stopword_bytes(w: &[u8]) -> bool {
    matches!(
        w,
        // English
        b"the" | b"be" | b"to" | b"of" | b"and" | b"a" | b"in" | b"that" | b"have" | b"i"
            | b"it" | b"for" | b"not" | b"on" | b"with" | b"he" | b"as" | b"you" | b"do" | b"at"
            | b"this" | b"but" | b"his" | b"by" | b"from" | b"they" | b"we" | b"say" | b"her"
            | b"she" | b"or" | b"an" | b"will" | b"my" | b"one" | b"all" | b"would" | b"there"
            | b"their" | b"what" | b"so" | b"up" | b"out" | b"if" | b"about" | b"who" | b"get"
            | b"which" | b"go" | b"me" | b"when" | b"make" | b"can" | b"like" | b"time" | b"no"
            | b"just" | b"him" | b"know" | b"take" | b"into" | b"your" | b"some" | b"could"
            | b"them" | b"than" | b"then" | b"now" | b"only" | b"its" | b"also" | b"are"
            | b"was" | b"were" | b"been" | b"has" | b"had" | b"is" | b"more"
            // German
            | b"der" | b"die" | b"das" | b"und" | b"ist" | b"nicht" | b"ein" | b"eine" | b"zu"
            | b"mit" | b"sich" | b"auf" | b"von" | b"den" | b"dem" | b"des" | b"im" | b"auch"
            | b"als" | b"es" | b"sind" | b"war" | b"werden" | b"bei" | b"nach" | b"wie" | b"aus"
            // French
            | b"le" | b"la" | b"les" | b"de" | b"du" | b"et" | b"un" | b"une" | b"est" | b"pour"
            | b"dans" | b"que" | b"qui" | b"pas" | b"sur" | b"plus" | b"par" | b"au" | b"aux"
            | b"avec" | b"ce" | b"il" | b"elle" | b"nous" | b"vous" | b"sont" | b"mais" | b"ou"
            // Spanish / Portuguese / Italian
            | b"el" | b"los" | b"las" | b"del" | b"en" | b"por" | b"con" | b"para" | b"una"
            | b"su" | b"se" | b"al" | b"lo" | b"como" | b"pero" | b"sus" | b"o" | b"os" | b"um"
            | b"uma" | b"em" | b"da" | b"dos" | b"di" | b"che" | b"per" | b"non" | b"nel"
            | b"della" | b"dei" | b"sono"
            // Dutch
            | b"het" | b"een" | b"van" | b"op" | b"met" | b"voor" | b"zijn" | b"aan" | b"ook"
    )
}

#[inline]
fn is_cjk_stopchar(c: char) -> bool {
    matches!(
        c,
        '的' | '了'
            | '是'
            | '在'
            | '和'
            | '有'
            | '不'
            | '这'
            | '为'
            | '与'
            | '之'
            | '也'
            | '就'
            | '都'
            | '而'
            | '及'
            | '着'
            | '或'
            | '于'
            | '将'
            | '对'
            | '被'
            | '把'
            | '从'
            | 'の'
            | 'に'
            | 'を'
            | 'は'
            | 'が'
            | 'で'
            | 'て'
            | 'と'
            | 'も'
            | 'な'
            | 'た'
            | 'し'
            | '이'
            | '가'
            | '은'
            | '는'
            | '을'
            | '를'
            | '의'
            | '에'
            | '도'
            | '로'
    )
}

#[inline]
fn is_cjk(c: char) -> bool {
    matches!(
        c,
        '\u{4E00}'..='\u{9FFF}' | '\u{3040}'..='\u{30FF}' | '\u{AC00}'..='\u{D7AF}'
    )
}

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

/// 单遍扫描得到的完整块文本统计（与先规范空白再分别扫描逐 bit 等价）。
#[derive(Clone, Copy, Default)]
pub(crate) struct BlockTextStats {
    pub text_bytes: u32,
    pub words: u32,
    pub stops: u32,
    pub avg_wlen: f32,
    pub cstats: CharStats,
    pub short_hash: Option<u64>,
}

/// 仅数链接文本词数（ASCII 字节快速路径，零堆分配）。
pub(crate) fn count_words_only(text: &str) -> u32 {
    if text.is_ascii() {
        let mut words = 0u32;
        let mut in_word = false;
        for &b in text.as_bytes() {
            if b.is_ascii_alphanumeric() {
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

/// 单遍融合统计：同时完成规范字节数、词数/多语言停用词、平均词长、5 类字符统计与 Shannon 熵、短块哈希。
pub(crate) fn analyze_block_text(text: &str) -> BlockTextStats {
    if text.is_ascii() {
        analyze_ascii(text.as_bytes())
    } else {
        analyze_unicode(text)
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
) -> BlockTextStats {
    let avg_wlen = if words > 0 {
        word_chars as f32 / words as f32
    } else {
        0.0
    };
    let cstats = if total_non_ws == 0 {
        CharStats::default()
    } else {
        let t = total_non_ws as f32;
        let alpha_ascii = (lower + upper).max(1) as f32;
        let mut entropy = 0.0f32;
        for &cnt in &[lower, upper, digit, punct + sym, non_ascii] {
            if cnt > 0 && cnt < total_non_ws {
                let p = cnt as f32 / t;
                entropy -= p * p.log2();
            }
        }
        CharStats {
            punct_cnt: punct as f32,
            ends_sent: f32::from(ends_sent),
            starts_upper: f32::from(starts_upper),
            digit_ratio: digit as f32 / t,
            upper_ratio: upper as f32 / alpha_ascii,
            sym_ratio: sym as f32 / t,
            entropy,
        }
    };
    BlockTextStats {
        text_bytes,
        words,
        stops,
        avg_wlen,
        cstats,
        short_hash: (text_bytes <= 80).then(|| hash.finish()),
    }
}

fn analyze_ascii(bytes: &[u8]) -> BlockTextStats {
    let mut text_bytes = 0u32;
    let mut in_ws = true;
    let mut words = 0u32;
    let mut stops = 0u32;
    let mut word_chars = 0u32;
    let mut buf = [0u8; 24];
    let mut wlen = 0usize;

    let mut total_non_ws = 0u32;
    let mut lower = 0u32;
    let mut upper = 0u32;
    let mut digit = 0u32;
    let mut punct = 0u32;
    let mut sym = 0u32;
    let mut first_b = 0u8;
    let mut last_b = 0u8;
    let mut hash = Fnv64::new();

    for &b in bytes {
        if b.is_ascii_whitespace() {
            if wlen > 0 {
                words += 1;
                word_chars += wlen as u32;
                if wlen <= 12 && is_latin_stopword_bytes(&buf[..wlen]) {
                    stops += 1;
                }
                wlen = 0;
            }
            in_ws = true;
            continue;
        }
        if in_ws {
            if total_non_ws > 0 {
                text_bytes += 1; // 词间单空格
            } else {
                first_b = b;
            }
            in_ws = false;
        }
        text_bytes += 1;
        total_non_ws += 1;
        last_b = b;

        if b.is_ascii_lowercase() {
            lower += 1;
            if wlen < buf.len() {
                buf[wlen] = b;
            }
            wlen += 1;
            if text_bytes <= 84 {
                hash.write_bytes(&[b]);
            }
        } else if b.is_ascii_uppercase() {
            upper += 1;
            let lb = b + 32;
            if wlen < buf.len() {
                buf[wlen] = lb;
            }
            wlen += 1;
            if text_bytes <= 84 {
                hash.write_bytes(&[lb]);
            }
        } else if b.is_ascii_digit() {
            digit += 1;
            if wlen < buf.len() {
                buf[wlen] = b;
            }
            wlen += 1;
            if text_bytes <= 84 {
                hash.write_bytes(&[b]);
            }
        } else {
            if wlen > 0 {
                words += 1;
                word_chars += wlen as u32;
                if wlen <= 12 && is_latin_stopword_bytes(&buf[..wlen]) {
                    stops += 1;
                }
                wlen = 0;
            }
            match b {
                b',' | b'.' | b'!' | b'?' | b';' | b':' => punct += 1,
                b'$' | b'%' | b'|' => sym += 1,
                _ => {}
            }
        }
    }
    if wlen > 0 {
        words += 1;
        word_chars += wlen as u32;
        if wlen <= 12 && is_latin_stopword_bytes(&buf[..wlen]) {
            stops += 1;
        }
    }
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
    )
}

fn analyze_unicode(text: &str) -> BlockTextStats {
    let mut text_bytes = 0u32;
    let mut in_ws = true;
    let mut words = 0u32;
    let mut stops = 0u32;
    let mut word_chars = 0u32;
    let mut buf = [0u8; 24];
    let mut wlen = 0usize;
    let mut ascii_word = true;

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

    let flush = |words: &mut u32,
                 stops: &mut u32,
                 word_chars: &mut u32,
                 buf: &[u8; 24],
                 wlen: &mut usize,
                 ascii_word: &mut bool| {
        if *wlen > 0 {
            *words += 1;
            *word_chars += *wlen as u32;
            if *ascii_word && *wlen <= 12 && is_latin_stopword_bytes(&buf[..*wlen]) {
                *stops += 1;
            }
            *wlen = 0;
            *ascii_word = true;
        }
    };

    for c in text.chars() {
        if c.is_whitespace() {
            flush(
                &mut words,
                &mut stops,
                &mut word_chars,
                &buf,
                &mut wlen,
                &mut ascii_word,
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
        } else if matches!(
            c,
            '$' | '€'
                | '£'
                | '¥'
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
            );
            words += 1;
            word_chars += 1;
            if is_cjk_stopchar(c) {
                stops += 1;
            }
            if text_bytes <= 84 {
                hash.write_u32(c as u32);
            }
        } else if c.is_alphanumeric() {
            if c.is_ascii() {
                let lb = (c as u8).to_ascii_lowercase();
                if wlen < buf.len() {
                    buf[wlen] = lb;
                }
                wlen += 1;
                if text_bytes <= 84 {
                    hash.write_bytes(&[lb]);
                }
            } else {
                ascii_word = false;
                wlen += 1;
                if text_bytes <= 84 {
                    for lc in c.to_lowercase() {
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
    )
}
