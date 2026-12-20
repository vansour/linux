/// 显示宽度：中日韩字符占 2 列，其余占 1 列。
///
/// 区间表与 bash 版 lib/ui.sh 的 _str_width 保持一致，
/// 保证菜单 / 键值行与旧版逐列对齐。
pub fn str_width(s: &str) -> usize {
    let stripped = strip_ansi(s);
    stripped.chars().map(char_width).sum()
}

pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                // CSI: 参数字节 0x30-0x3F，中间字节 0x20-0x2F，终止字节 0x40-0x7E
                while let Some(&n) = chars.peek() {
                    if ('\x20'..='\x3f').contains(&n) {
                        chars.next();
                    } else {
                        break;
                    }
                }
                if let Some(&n) = chars.peek() {
                    if ('\x40'..='\x7e').contains(&n) {
                        chars.next();
                    }
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

fn char_width(c: char) -> usize {
    let code = c as u32;
    if code < 0x1100 {
        return 1;
    }
    let wide = (0x1100..=0x115F).contains(&code)
        || code == 0x2329
        || code == 0x232A
        || ((0x2E80..=0xA4CF).contains(&code) && code != 0x303F)
        || (0xAC00..=0xD7A3).contains(&code)
        || (0xF900..=0xFAFF).contains(&code)
        || (0xFE10..=0xFE19).contains(&code)
        || (0xFE30..=0xFE6F).contains(&code)
        || (0xFF00..=0xFF60).contains(&code)
        || (0xFFE0..=0xFFE6).contains(&code)
        || (0x1F300..=0x1F9FF).contains(&code)
        || (0x20000..=0x3FFFD).contains(&code);
    if wide { 2 } else { 1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_is_one_per_char() {
        assert_eq!(str_width("abc"), 3);
        assert_eq!(str_width(""), 0);
    }

    #[test]
    fn cjk_is_two_per_char() {
        assert_eq!(str_width("主机名"), 6);
        assert_eq!(str_width("管理方式"), 8);
        assert_eq!(str_width("当前 DNS"), 8);
    }

    #[test]
    fn ansi_codes_ignored() {
        assert_eq!(str_width("\x1b[1;32mok\x1b[0m"), 2);
        assert_eq!(str_width("\x1b[36m中文\x1b[0m"), 4);
    }

    #[test]
    fn mixed() {
        assert_eq!(str_width("权限: root"), 10);
    }

    #[test]
    fn fullwidth_and_emoji() {
        assert_eq!(str_width("，"), 2);
        assert_eq!(str_width("👋"), 2);
    }
}
