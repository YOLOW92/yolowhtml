//! 多语言停用词与跨站点模板噪声短语词典（O(1) 编译期 1024 槽 u64 哈希表 + AVX2 Teddy SIMD 预筛）。

use std::sync::LazyLock;

use aho_corasick::{AhoCorasick, AhoCorasickBuilder};

/// 自动选用 AVX2 Teddy SIMD 预筛（不再强制标量 DFA，扫描速度提升 5–10×）。
static NOISE_HEADING_AC: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasickBuilder::new()
        .ascii_case_insensitive(true)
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

/// 跨站点通用的非正文小节标题线索（SIMD 预筛，零堆分配）。
#[inline]
pub(crate) fn is_noise_heading_text(s: &str) -> bool {
    let trimmed = s.trim();
    if trimmed.is_empty() || trimmed.len() > 90 {
        return false;
    }
    NOISE_HEADING_AC.is_match(trimmed)
}

/// 跨站点通用的 Cookie 横幅 / 版权声明文本线索（SIMD 预筛，零堆分配）。
#[inline]
pub(crate) fn is_cookie_or_legal_text(s: &str) -> bool {
    if s.len() < 12 || s.len() > 800 {
        return false;
    }
    COOKIE_LEGAL_AC.is_match(s)
}

/// 将 1..=6 字节 ASCII 小写词紧致编码为一个非零 `u64`（高 8 位存长度，低 48 位存字节）。
#[inline(always)]
const fn pack_short_word(w: &[u8]) -> u64 {
    let n = w.len();
    if n == 0 || n > 6 {
        return 0;
    }
    let mut k = (n as u64) << 56;
    let mut i = 0;
    while i < n {
        k |= (w[i] as u64) << (i * 8);
        i += 1;
    }
    k
}

const STOP_MASK: usize = 1023;
const STOP_WORDS: &[&[u8]] = &[
    // English
    b"the", b"be", b"to", b"of", b"and", b"a", b"in", b"that", b"have", b"i", b"it", b"for", b"not",
    b"on", b"with", b"he", b"as", b"you", b"do", b"at", b"this", b"but", b"his", b"by", b"from",
    b"they", b"we", b"say", b"her", b"she", b"or", b"an", b"will", b"my", b"one", b"all", b"would",
    b"there", b"their", b"what", b"so", b"up", b"out", b"if", b"about", b"who", b"get", b"which",
    b"go", b"me", b"when", b"make", b"can", b"like", b"time", b"no", b"just", b"him", b"know",
    b"take", b"into", b"your", b"some", b"could", b"them", b"than", b"then", b"now", b"only",
    b"its", b"also", b"are", b"was", b"were", b"been", b"has", b"had", b"is", b"more",
    // German
    b"der", b"die", b"das", b"und", b"ist", b"nicht", b"ein", b"eine", b"zu", b"mit", b"sich",
    b"auf", b"von", b"den", b"dem", b"des", b"im", b"auch", b"als", b"es", b"sind", b"war",
    b"werden", b"bei", b"nach", b"wie", b"aus", // French
    b"le", b"la", b"les", b"de", b"du", b"et", b"un", b"une", b"est", b"pour", b"dans", b"que",
    b"qui", b"pas", b"sur", b"plus", b"par", b"au", b"aux", b"avec", b"ce", b"il", b"elle",
    b"nous", b"vous", b"sont", b"mais", b"ou", // Spanish / Portuguese / Italian
    b"el", b"los", b"las", b"del", b"en", b"por", b"con", b"para", b"una", b"su", b"se", b"al",
    b"lo", b"como", b"pero", b"sus", b"o", b"os", b"um", b"uma", b"em", b"da", b"dos", b"di",
    b"che", b"per", b"non", b"nel", b"della", b"dei", b"sono", // Dutch
    b"het", b"een", b"van", b"op", b"met", b"voor", b"zijn", b"aan", b"ook",
    // Polish / Turkish / Indonesian / Vietnamese
    b"nie", b"jest", b"na", b"ze", b"od", b"po", b"za", b"jak", b"co", b"czy", b"ve", b"bir", b"bu",
    b"ile", b"olarak", b"daha", b"gibi", b"var", b"ama", b"yang", b"dan", b"ke", b"dari", b"ini",
    b"itu", b"dengan", b"untuk", b"pada", b"adalah", b"tidak", b"dalam", b"atau", b"akan", b"juga",
    b"cua", b"va", b"cho", b"voi", b"khong", b"cac", b"mot", b"trong",
];

static STOP_TABLE: [u64; 1024] = {
    let mut t = [0u64; 1024];
    let mut i = 0;
    while i < STOP_WORDS.len() {
        let k = pack_short_word(STOP_WORDS[i]);
        let mut idx = (k.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 54) as usize;
        loop {
            if t[idx] == 0 || t[idx] == k {
                t[idx] = k;
                break;
            }
            idx = (idx + 1) & STOP_MASK;
        }
        i += 1;
    }
    t
};

/// 多语言高频功能词 O(1) 哈希查表（覆盖 EN/DE/FR/ES/IT/PT/NL/PL/TR/ID/VI，全部词长 ≤ 6）。
#[inline(always)]
pub(crate) fn is_latin_stopword_bytes(w: &[u8]) -> bool {
    let k = pack_short_word(w);
    if k == 0 {
        return false;
    }
    let mut idx = (k.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 54) as usize;
    loop {
        let slot = STOP_TABLE[idx];
        if slot == k {
            return true;
        }
        if slot == 0 {
            return false;
        }
        idx = (idx + 1) & STOP_MASK;
    }
}

/// 非拉丁字母（俄语西里尔 / 阿拉伯语）高频功能词，改善非英语网页停用词密度信号。
#[inline]
pub(super) fn is_non_latin_stopword(w: &str) -> bool {
    matches!(
        w,
        // Russian
        "и" | "в" | "во" | "не" | "что" | "он" | "на" | "я" | "с" | "со" | "как" | "а" | "то"
            | "все" | "она" | "так" | "его" | "но" | "да" | "ты" | "к" | "у" | "же" | "вы" | "за"
            | "бы" | "по" | "только" | "ее" | "мне" | "было" | "вот" | "от" | "меня" | "еще"
            | "нет" | "о" | "из" | "ему" | "когда" | "даже" | "ли" | "если" | "уже" | "или"
            | "ни" | "быть" | "был" | "него" | "до" | "вас" | "для" | "мы" | "их" | "чем"
            | "была" | "без" | "под" | "будет" | "кто" | "этот" | "того" | "этого" | "один"
            | "чтобы" | "были" | "при" | "после" | "над" | "более" | "тот" | "через" | "эти"
            | "нас" | "всего" | "них" | "это"
            // Arabic
            | "في" | "من" | "على" | "إلى" | "عن" | "مع" | "هذا" | "هذه" | "التي" | "الذي"
            | "أن" | "إن" | "كان" | "لا" | "ما" | "هو" | "هي" | "أو" | "كل" | "بعد" | "قبل"
            | "بين" | "حتى" | "عند" | "ذلك" | "تلك" | "كما" | "ولكن" | "لكن" | "قد" | "لم"
            | "لن" | "منذ" | "حيث" | "غير" | "بعض" | "وهو" | "وهي" | "إلا"
    )
}

#[inline]
pub(super) fn is_cjk_stopchar(c: char) -> bool {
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
pub(super) fn is_cjk(c: char) -> bool {
    matches!(
        c,
        '\u{4E00}'..='\u{9FFF}' | '\u{3040}'..='\u{30FF}' | '\u{AC00}'..='\u{D7AF}'
    )
}
