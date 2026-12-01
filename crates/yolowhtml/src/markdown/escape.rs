//! 文本转义：Markdown 特殊字符、行首块标记、公式片段。

use super::*;

/// ASCII 字节分类表：位 0 为空白，位 1 为可能需要 Markdown 转义的特殊字符。
static ASCII_MD_CLASS: [u8; 256] = {
    let mut t = [0u8; 256];
    t[b' ' as usize] = 1;
    t[b'\t' as usize] = 1;
    t[b'\n' as usize] = 1;
    t[0x0b] = 1;
    t[0x0c] = 1;
    t[b'\r' as usize] = 1;
    t[b'\\' as usize] = 2;
    t[b'*' as usize] = 2;
    t[b'_' as usize] = 2;
    t[b'~' as usize] = 2;
    t[b'<' as usize] = 2;
    t[b'[' as usize] = 2;
    t[b'&' as usize] = 2;
    t
};

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn is_clean_md_ascii_avx2(b: &[u8]) -> bool {
    use std::arch::x86_64::*;

    let v1f = _mm256_set1_epi8(0x1f);
    let v20 = _mm256_set1_epi8(0x20);
    let v0f = _mm256_set1_epi8(0x0f);
    // 2-nibble vpshufb 精确集合检测 {& (0x26), * (0x2A), < (0x3C), [ (0x5B), \ (0x5C), _ (0x5F), ~ (0x7E)}
    let lo_lut = _mm256_setr_epi8(
        0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 4, 6, 0, 8, 4, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 4, 6, 0,
        8, 4,
    );
    let hi_lut = _mm256_setr_epi8(
        0, 0, 1, 2, 0, 4, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 2, 0, 4, 0, 8, 0, 0, 0, 0, 0, 0,
        0, 0,
    );

    let mut i = 0usize;
    let mut prev_sp = false;
    while i + 32 <= b.len() {
        // SAFETY: `i + 32 <= b.len()`.
        let v = unsafe { _mm256_loadu_si256(b.as_ptr().add(i).cast::<__m256i>()) };
        // 所有字节均须在 [0x20..=0x7F]（排除了非 ASCII 及全部控制字符 \t/\n/\r 等）
        if _mm256_movemask_epi8(_mm256_cmpgt_epi8(v, v1f)) != -1i32 {
            return false;
        }
        let lo = _mm256_and_si256(v, v0f);
        let hi = _mm256_and_si256(_mm256_srli_epi16(v, 4), v0f);
        let hit = _mm256_and_si256(
            _mm256_shuffle_epi8(lo_lut, lo),
            _mm256_shuffle_epi8(hi_lut, hi),
        );
        if _mm256_testz_si256(hit, hit) == 0 {
            return false;
        }
        let sp = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v, v20)) as u32;
        if (sp & (sp >> 1)) != 0 || (prev_sp && (sp & 1) != 0) {
            return false;
        }
        prev_sp = (sp >> 31) != 0;
        i += 32;
    }
    while i < b.len() {
        let c = b[i];
        if !(0x20..0x80).contains(&c) || ASCII_MD_CLASS[c as usize] == 2 {
            return false;
        }
        if c == b' ' {
            if prev_sp {
                return false;
            }
            prev_sp = true;
        } else {
            prev_sp = false;
        }
        i += 1;
    }
    true
}

/// 快速判定 ASCII 字节串是否无需空白折叠且不含任何 Markdown 特殊转义字符。
#[inline]
pub(super) fn is_clean_md_ascii(b: &[u8]) -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        if b.len() >= 32 && std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: runtime feature check confirmed AVX2 support.
            return unsafe { is_clean_md_ascii_avx2(b) };
        }
    }
    let mut prev_sp = false;
    for &c in b {
        if !(0x20..0x80).contains(&c) || ASCII_MD_CLASS[c as usize] == 2 {
            return false;
        }
        if c == b' ' {
            if prev_sp {
                return false;
            }
            prev_sp = true;
        } else {
            prev_sp = false;
        }
    }
    true
}

/// 文本节点：折叠空白后按 CommonMark 规则做最少的转义（自研）。只在字符真会被解析成格式时才加反斜杠：
/// 成对出现、贴着文字的 `*` `_` `~`（词中间的 `_` 不算）、像标签的 `<`、会构成链接的 `[`、
/// 像实体的 `&`、标点前的 `\`。`a_b_c`、`2 * 3`、`5%` 这类保持原样，大模型读起来也干净。
/// 反引号不转义：网页正文里成对的反引号几乎都是作者写的 Markdown 没被渲染（原意就是代码），
/// 单个的凑不成代码，本来就安全。
pub(super) fn push_text(t: &str, out: &mut String, tex: bool) {
    if is_clean_md_ascii(t.as_bytes()) {
        out.push_str(t);
        return;
    }
    if t.is_ascii() {
        let bytes = t.as_bytes();
        let start = out.len();
        out.reserve(bytes.len());
        let mut special = 0u8;
        let mut i = 0;
        while i < bytes.len() {
            let cls = ASCII_MD_CLASS[bytes[i] as usize];
            if cls == 1 {
                out.push(' ');
                i += 1;
                while i < bytes.len() && ASCII_MD_CLASS[bytes[i] as usize] == 1 {
                    i += 1;
                }
            } else {
                let seg_start = i;
                special |= cls;
                i += 1;
                while i < bytes.len() {
                    let c = ASCII_MD_CLASS[bytes[i] as usize];
                    if c == 1 {
                        break;
                    }
                    special |= c;
                    i += 1;
                }
                out.push_str(&t[seg_start..i]);
            }
        }
        if special == 0 {
            return;
        }
        if !tex {
            escape_ascii_in_place(out, start);
            return;
        }
        let seg = out.split_off(start);
        escape_chars_into(&seg, out, true);
        return;
    }

    let start = out.len();
    collapse_whitespace_into(t, out);
    if !out.as_bytes()[start..]
        .iter()
        .any(|&b| ASCII_MD_CLASS[b as usize] == 2)
    {
        return;
    }
    let seg = out.split_off(start);
    escape_chars_into(&seg, out, tex);
}

/// 纯 ASCII 无公式快速转义路径：栈缓冲避免 `split_off` 与 `Vec<char>` 两次堆分配。
fn escape_ascii_in_place(out: &mut String, start: usize) {
    let seg_len = out.len() - start;
    let before = out[..start].chars().next_back();
    let mut stack_buf = [0u8; 512];
    let heap_buf;
    let bytes: &[u8] = if seg_len <= stack_buf.len() {
        stack_buf[..seg_len].copy_from_slice(&out.as_bytes()[start..]);
        out.truncate(start);
        &stack_buf[..seg_len]
    } else {
        heap_buf = out.as_bytes()[start..].to_vec();
        out.truncate(start);
        &heap_buf
    };

    let (mut stars, mut unders, mut tildes) = (0usize, 0usize, 0usize);
    for &b in bytes {
        match b {
            b'*' => stars += 1,
            b'_' => unders += 1,
            b'~' => tildes += 1,
            _ => {}
        }
    }
    let ws = |o: Option<char>| o.is_none_or(char::is_whitespace);
    let alnum = |o: Option<char>| o.is_some_and(char::is_alphanumeric);
    let mut next_close: Vec<usize> = Vec::new();
    let mut last_copied = 0usize;

    for (i, &b) in bytes.iter().enumerate() {
        if ASCII_MD_CLASS[b as usize] != 2 {
            continue;
        }
        let p = if i > 0 {
            Some(bytes[i - 1] as char)
        } else {
            before
        };
        let n = bytes.get(i + 1).map(|&x| x as char);
        let esc = match b {
            b'\\' => n.is_some_and(|n| n.is_ascii_punctuation()),
            b'*' => stars >= 2 && !(ws(p) && ws(n)),
            b'~' => tildes >= 2 && !(ws(p) && ws(n)),
            b'_' => unders >= 2 && !(ws(p) && ws(n)) && !(alnum(p) && alnum(n)),
            b'<' => n.is_some_and(|n| n.is_ascii_alphabetic() || matches!(n, '/' | '!' | '?')),
            b'[' => {
                if next_close.is_empty() {
                    next_close = vec![usize::MAX; bytes.len() + 1];
                    for k in (0..bytes.len()).rev() {
                        next_close[k] = if bytes[k] == b']' {
                            k
                        } else {
                            next_close[k + 1]
                        };
                    }
                }
                let j = next_close[i + 1];
                j != usize::MAX && matches!(bytes.get(j + 1), Some(b'(' | b'['))
            }
            b'&' => entity_like_bytes(&bytes[i + 1..]),
            _ => false,
        };
        if esc {
            if let Ok(s) = std::str::from_utf8(&bytes[last_copied..i]) {
                out.push_str(s);
            }
            out.push('\\');
            last_copied = i;
        }
    }
    if let Ok(s) = std::str::from_utf8(&bytes[last_copied..]) {
        out.push_str(s);
    }
}

fn entity_like_bytes(rest: &[u8]) -> bool {
    let semi = rest.iter().take(34).position(|&c| c == b';');
    let Some(end) = semi else { return false };
    let body = &rest[..end];
    match body {
        [b'#', b'x' | b'X', hex @ ..] => {
            (1..=6).contains(&hex.len()) && hex.iter().all(u8::is_ascii_hexdigit)
        }
        [b'#', dec @ ..] => (1..=7).contains(&dec.len()) && dec.iter().all(u8::is_ascii_digit),
        [first, more @ ..] => {
            first.is_ascii_alphabetic()
                && !more.is_empty()
                && more.iter().all(u8::is_ascii_alphanumeric)
        }
        [] => false,
    }
}

fn escape_chars_into(seg: &str, out: &mut String, tex: bool) {
    let chars: Vec<char> = seg.chars().collect();
    // 可能有公式的页面：正文里未渲染的 TeX（MathJax 在浏览器里才渲染）原样保留，不转义
    let protected = if tex { tex_spans(&chars) } else { Vec::new() };
    let (mut stars, mut unders, mut tildes) = (0usize, 0usize, 0usize);
    for &c in &chars {
        match c {
            '*' => stars += 1,
            '_' => unders += 1,
            '~' => tildes += 1,
            _ => {}
        }
    }
    let before = out.chars().next_back();
    let ws = |o: Option<char>| o.is_none_or(char::is_whitespace);
    let alnum = |o: Option<char>| o.is_some_and(char::is_alphanumeric);
    // 每个位置之后第一个 `]` 的下标，遇到第一个 `[` 时才建：大量不配对的 `[` 时逐个往后找
    // 是平方复杂度（模糊测试找到的）
    let mut next_close: Vec<usize> = Vec::new();
    // 受保护区间按位置排好序、互不重叠，跟着下标往前走
    let mut span = 0;
    for (i, &c) in chars.iter().enumerate() {
        while protected.get(span).is_some_and(|&(_, b)| b <= i) {
            span += 1;
        }
        if protected.get(span).is_some_and(|&(a, _)| a <= i) {
            out.push(c);
            continue;
        }
        let p = if i > 0 { Some(chars[i - 1]) } else { before };
        let n = chars.get(i + 1).copied();
        let esc = match c {
            '\\' => n.is_some_and(|n| n.is_ascii_punctuation()),
            '*' => stars >= 2 && !(ws(p) && ws(n)),
            '~' => tildes >= 2 && !(ws(p) && ws(n)),
            '_' => unders >= 2 && !(ws(p) && ws(n)) && !(alnum(p) && alnum(n)),
            '<' => n.is_some_and(|n| n.is_ascii_alphabetic() || matches!(n, '/' | '!' | '?')),
            '[' => {
                if next_close.is_empty() {
                    next_close = vec![usize::MAX; chars.len() + 1];
                    for k in (0..chars.len()).rev() {
                        next_close[k] = if chars[k] == ']' {
                            k
                        } else {
                            next_close[k + 1]
                        };
                    }
                }
                let j = next_close[i + 1];
                j != usize::MAX && matches!(chars.get(j + 1), Some('(' | '['))
            }
            '&' => entity_like(&chars[i + 1..]),
            _ => false,
        };
        if esc {
            out.push('\\');
        }
        out.push(c);
    }
}

/// 文本里未渲染的 TeX 片段：`$$…$$`、`\[…\]`、`\(…\)`、`$…$`（`$` 后不是空格、前一个 `$` 前不是空格，
/// 结尾 `$` 后面不是数字，免得把 "$5 and $10" 当成公式）。返回字符下标区间。
pub(super) fn tex_spans(chars: &[char]) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let find = |from: usize, pat: &[char]| {
        (from..chars.len().saturating_sub(pat.len() - 1)).find(|&k| chars[k..].starts_with(pat))
    };
    // 某种收尾符从某处往后已经找不到时，后面同类的开头都不用再找（否则平方复杂度）
    let mut missing = [false; 3];
    let mut i = 0;
    while i < chars.len() {
        let two = chars.get(i..i + 2);
        let close: Option<(usize, &[char])> = match two {
            Some(['$', '$']) => Some((0, &['$', '$'])),
            Some(['\\', '[']) => Some((1, &['\\', ']'])),
            Some(['\\', '(']) => Some((2, &['\\', ')'])),
            _ => None,
        };
        if let Some((kind, close)) = close
            && !missing[kind]
        {
            match find(i + 2, close) {
                Some(end) => {
                    spans.push((i, end + 2));
                    i = end + 2;
                    continue;
                }
                None => missing[kind] = true,
            }
        }
        if chars[i] == '$'
            && chars.get(i + 1).is_some_and(|c| !c.is_whitespace())
            && let Some(end) = (i + 1..chars.len()).find(|&k| chars[k] == '$')
            && !chars[end - 1].is_whitespace()
            && !chars.get(end + 1).is_some_and(char::is_ascii_digit)
        {
            spans.push((i, end + 1));
            i = end + 1;
            continue;
        }
        i += 1;
    }
    spans
}

/// `&` 后面像 HTML 实体（`&amp;`、`&#123;`、`&#x1F;`）。
pub(super) fn entity_like(rest: &[char]) -> bool {
    let semi = rest.iter().take(34).position(|&c| c == ';');
    let Some(end) = semi else { return false };
    let body = &rest[..end];
    match body {
        ['#', 'x' | 'X', hex @ ..] => {
            (1..=6).contains(&hex.len()) && hex.iter().all(char::is_ascii_hexdigit)
        }
        ['#', dec @ ..] => (1..=7).contains(&dec.len()) && dec.iter().all(char::is_ascii_digit),
        [first, more @ ..] => {
            first.is_ascii_alphabetic()
                && !more.is_empty()
                && more.iter().all(char::is_ascii_alphanumeric)
        }
        [] => false,
    }
}

/// 段落里一行的开头像块级标记时转义（行从 `start` 开始，已经折叠成单行）。
pub(super) fn escape_block_start(text: &mut String, start: usize) {
    let line = &text[start..];
    let b = line.as_bytes();
    let only = |set: &[u8]| b.iter().all(|c| set.contains(c) || *c == b' ');
    let thematic = |c: u8| only(&[c]) && b.iter().filter(|&&x| x == c).count() >= 3;
    let at = match b.first() {
        Some(b'#') => {
            let n = b.iter().take_while(|&&c| c == b'#').count();
            (n <= 6 && matches!(b.get(n), None | Some(b' '))).then_some(0)
        }
        Some(b'-' | b'+' | b'*') => {
            (matches!(b.get(1), None | Some(b' ')) || thematic(b[0]) || only(b"-")).then_some(0)
        }
        Some(b'_') => thematic(b'_').then_some(0),
        Some(b'=') => only(b"=").then_some(0),
        Some(b'>') => Some(0),
        Some(b'~') => line.starts_with("~~~").then_some(0),
        Some(b'|') => None,
        Some(c) if c.is_ascii_digit() => {
            let n = b.iter().take_while(|c| c.is_ascii_digit()).count();
            (n <= 9
                && matches!(b.get(n), Some(b'.' | b')'))
                && matches!(b.get(n + 1), None | Some(b' ')))
            .then_some(n)
        }
        _ => None,
    };
    if let Some(i) = at {
        text.insert(start + i, '\\');
    }
}

/// 表格单元格里不会出现列表、标题、引用，段落开头为此加的转义去掉（零分配原地修改）。
pub(super) fn unescape_block_start_owned(mut cell: String) -> String {
    let b = cell.as_bytes();
    if b.first() == Some(&b'\\')
        && matches!(
            b.get(1),
            Some(b'#' | b'-' | b'+' | b'*' | b'>' | b'=' | b'_' | b'~')
        )
    {
        cell.remove(0);
        return cell;
    }
    let n = b.iter().take_while(|c| c.is_ascii_digit()).count();
    if n > 0 && b.get(n) == Some(&b'\\') && matches!(b.get(n + 1), Some(b'.' | b')')) {
        cell.remove(n);
    }
    cell
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_clean_scalar(b: &[u8]) -> bool {
        let mut prev_sp = false;
        for &c in b {
            if !(0x20..0x80).contains(&c) || ASCII_MD_CLASS[c as usize] == 2 {
                return false;
            }
            if c == b' ' {
                if prev_sp {
                    return false;
                }
                prev_sp = true;
            } else {
                prev_sp = false;
            }
        }
        true
    }

    #[test]
    fn clean_md_ascii_matches_scalar_for_all_bytes_and_boundaries() {
        // Test every single byte value at positions 0, 15, 31, 32, 63 inside a 64-byte clean buffer
        for pos in [0usize, 15, 31, 32, 63] {
            for b in 0u8..=255 {
                let mut buf = [b'a'; 64];
                buf[pos] = b;
                assert_eq!(
                    is_clean_md_ascii(&buf),
                    is_clean_scalar(&buf),
                    "mismatch for byte 0x{b:02x} at pos {pos}"
                );
            }
        }
        // Double space spanning 32-byte AVX2 chunk boundary (indices 31 & 32)
        let mut cross = [b'x'; 64];
        cross[31] = b' ';
        cross[32] = b' ';
        assert!(!is_clean_md_ascii(&cross));
        assert!(!is_clean_scalar(&cross));

        // Single spaces on alternating positions across boundary are clean
        let mut clean = [b'x'; 68];
        clean[0] = b' ';
        clean[31] = b' ';
        clean[33] = b' ';
        clean[63] = b' ';
        clean[67] = b' ';
        assert!(is_clean_md_ascii(&clean));
        assert!(is_clean_scalar(&clean));

        // Verify push_text fast path equals slow path on clean strings
        let s = std::str::from_utf8(&clean).unwrap();
        let mut out = String::new();
        push_text(s, &mut out, false);
        assert_eq!(out, s);
    }
}
