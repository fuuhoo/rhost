//! 浏览器按键 → X11 keysym 映射。
//!
//! RFB 的 KeyEvent 携带的是 X11 keysym（RFC 6143 §7.5.4）：修饰键本身也是
//! keysym（Shift_L 等），大小写与符号体现在按键产生的字符上（按住 Shift 时
//! 浏览器给出的是 "A" / "!"，直接取其码点即对应的 keysym）。
//!
//! 非 ASCII 字符：Latin-1 区间与 Unicode 码点一致；更靠后的码点用
//! `0x01000000 + codepoint` 的 Unicode keysym 形式。

/// 命名键 → keysym
fn named_key(key: &str) -> Option<u32> {
    let v = match key {
        "Enter" | "NumpadEnter" => 0xff0d,
        "Escape" => 0xff1b,
        "Backspace" => 0xff08,
        "Tab" => 0xff09,
        "Delete" => 0xffff,
        "Insert" => 0xff63,
        "Home" => 0xff50,
        "End" => 0xff57,
        "PageUp" => 0xff55,
        "PageDown" => 0xff56,
        "ArrowLeft" => 0xff51,
        "ArrowUp" => 0xff52,
        "ArrowRight" => 0xff53,
        "ArrowDown" => 0xff54,
        "F1" => 0xffbe,
        "F2" => 0xffbf,
        "F3" => 0xffc0,
        "F4" => 0xffc1,
        "F5" => 0xffc2,
        "F6" => 0xffc3,
        "F7" => 0xffc4,
        "F8" => 0xffc5,
        "F9" => 0xffc6,
        "F10" => 0xffc7,
        "F11" => 0xffc8,
        "F12" => 0xffc9,
        "Shift" => 0xffe1,
        "Control" => 0xffe3,
        "Alt" => 0xffe9,
        "Meta" => 0xffeb,
        "CapsLock" => 0xffe5,
        "ContextMenu" => 0xff67,
        "NumLock" => 0xff7f,
        "ScrollLock" => 0xff14,
        "Pause" => 0xff13,
        "PrintScreen" => 0xff61,
        _ => return None,
    };
    Some(v)
}

/// 浏览器 `KeyboardEvent.key` → X11 keysym
pub fn from_key(key: &str) -> Option<u32> {
    if key.is_empty() {
        return None;
    }
    if let Some(v) = named_key(key) {
        return Some(v);
    }
    let mut chars = key.chars();
    let c = chars.next()?;
    if chars.next().is_some() {
        // 多字符键名（非命名键）无法映射，交给调用方走文本输入
        return None;
    }
    let cp = c as u32;
    if cp <= 0xff {
        // Latin-1 与 Unicode 码点一致
        Some(cp)
    } else {
        // Unicode keysym：0x01000000 + 码点
        Some(0x0100_0000 + cp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 字母与数字取码点() {
        assert_eq!(from_key("a"), Some(0x61));
        assert_eq!(from_key("A"), Some(0x41));
        assert_eq!(from_key("1"), Some(0x31));
        assert_eq!(from_key("!"), Some(0x21));
        assert_eq!(from_key(" "), Some(0x20));
    }

    #[test]
    fn 命名键取标准键码() {
        assert_eq!(from_key("Enter"), Some(0xff0d));
        assert_eq!(from_key("Escape"), Some(0xff1b));
        assert_eq!(from_key("ArrowUp"), Some(0xff52));
        assert_eq!(from_key("F5"), Some(0xffc2));
        assert_eq!(from_key("Shift"), Some(0xffe1));
    }

    #[test]
    fn 非拉丁字符用_unicode_键码() {
        assert_eq!(from_key("中"), Some(0x0100_0000 + '中' as u32));
    }

    #[test]
    fn 无法映射时返回空() {
        assert_eq!(from_key(""), None);
        assert_eq!(from_key("Unidentified"), None);
    }
}
