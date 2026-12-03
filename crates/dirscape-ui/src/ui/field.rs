//! A single-line text field model (no rendering): text, caret, select-all.

#[derive(Clone, Debug, Default)]
pub struct TextField {
    pub text: String,
    /// Caret as a byte offset on a char boundary.
    pub cursor: usize,
    /// Everything is selected; the next edit replaces it.
    pub select_all: bool,
}

impl TextField {
    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.select_all = false;
    }

    pub fn set(&mut self, s: &str) {
        self.text = s.to_string();
        self.cursor = self.text.len();
        self.select_all = false;
    }

    fn replace_selection(&mut self) {
        if self.select_all {
            self.text.clear();
            self.cursor = 0;
            self.select_all = false;
        }
    }

    /// Insert typed text (control characters are dropped). True if the text changed.
    pub fn insert(&mut self, s: &str) -> bool {
        let clean: String = s.chars().filter(|c| !c.is_control()).collect();
        if clean.is_empty() {
            return false;
        }
        self.replace_selection();
        self.text.insert_str(self.cursor, &clean);
        self.cursor += clean.len();
        true
    }

    pub fn backspace(&mut self) -> bool {
        if self.select_all {
            let had = !self.text.is_empty();
            self.clear();
            return had;
        }
        if self.cursor == 0 {
            return false;
        }
        let prev = self.text[..self.cursor].char_indices().next_back().map(|(i, _)| i).unwrap_or(0);
        self.text.replace_range(prev..self.cursor, "");
        self.cursor = prev;
        true
    }

    pub fn delete(&mut self) -> bool {
        if self.select_all {
            let had = !self.text.is_empty();
            self.clear();
            return had;
        }
        if self.cursor >= self.text.len() {
            return false;
        }
        let next = self.text[self.cursor..].chars().next().map(|c| self.cursor + c.len_utf8()).unwrap_or(self.cursor);
        self.text.replace_range(self.cursor..next, "");
        true
    }

    pub fn left(&mut self) {
        self.select_all = false;
        if let Some((i, _)) = self.text[..self.cursor].char_indices().next_back() {
            self.cursor = i;
        }
    }

    pub fn right(&mut self) {
        self.select_all = false;
        if let Some(c) = self.text[self.cursor..].chars().next() {
            self.cursor += c.len_utf8();
        }
    }

    pub fn home(&mut self) {
        self.select_all = false;
        self.cursor = 0;
    }

    pub fn end(&mut self) {
        self.select_all = false;
        self.cursor = self.text.len();
    }

    /// Delete the word before the caret (Ctrl+Backspace).
    pub fn delete_word(&mut self) -> bool {
        if self.select_all {
            return self.backspace();
        }
        let before = &self.text[..self.cursor];
        let trimmed = before.trim_end();
        let start = trimmed.rfind(char::is_whitespace).map(|i| i + 1).unwrap_or(0);
        if start == self.cursor {
            return false;
        }
        self.text.replace_range(start..self.cursor, "");
        self.cursor = start;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_basics() {
        let mut f = TextField::default();
        assert!(f.insert("héllo"));
        assert_eq!(f.cursor, "héllo".len());
        f.left();
        f.left();
        assert!(f.backspace());
        assert_eq!(f.text, "hélo");
        assert!(f.delete());
        assert_eq!(f.text, "héo");
        f.home();
        assert!(!f.backspace());
        f.end();
        assert!(f.delete_word());
        assert_eq!(f.text, "");
    }

    #[test]
    fn select_all_replaces() {
        let mut f = TextField::default();
        f.set("abc def");
        f.select_all = true;
        f.insert("x");
        assert_eq!(f.text, "x");
        f.set("abc");
        f.select_all = true;
        assert!(f.backspace());
        assert!(f.text.is_empty());
    }

    #[test]
    fn control_chars_dropped() {
        let mut f = TextField::default();
        assert!(!f.insert("\n\t"));
        assert!(f.insert("a\nb"));
        assert_eq!(f.text, "ab");
    }
}
