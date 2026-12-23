//! Takes the emojis out of what models write. Code stays as it is: there they
//! may be what the program needs.

/// Goes through a text that arrives in pieces, cut anywhere.
#[derive(Default)]
pub struct Sieve {
    /// The letter and the length that open a code block, and close it.
    block: Option<(char, usize)>,
    /// The line that opens a block isn't over yet.
    opening: bool,
    /// How many backticks the code inside a line is between.
    span: Option<usize>,
    /// Backticks or tildes that just went by.
    marks: Option<(char, usize)>,
    /// Something other than list marks, quotes and spaces is on this line.
    words: bool,
    /// The last letter was taken out.
    gap: bool,
    /// What the last letter left was.
    last: Option<char>,
}

pub fn without(text: &str) -> String {
    Sieve::default().sift(text)
}

impl Sieve {
    pub fn sift(&mut self, more: &str) -> String {
        more.chars().filter(|letter| self.keeps(*letter)).collect()
    }

    fn keeps(&mut self, letter: char) -> bool {
        self.follow(letter);
        let code = self.block.is_some() || self.span.is_some();
        // What holds a family or a flag together. Alone it's part of words in
        // some scripts.
        let joins = self.gap && letter == '\u{200d}';
        if !code && (joins || is_emoji(letter)) {
            self.gap = true;
            return false;
        }
        // Only one of the spaces around it is still needed.
        let spare = self.gap && letter == ' ' && self.last.is_none_or(char::is_whitespace);
        self.gap = false;
        if !spare {
            self.last = Some(letter);
        }
        !spare
    }

    /// Keeps up with where code begins and ends.
    fn follow(&mut self, letter: char) {
        if let Some((mark, length)) = &mut self.marks
            && *mark == letter
        {
            *length += 1;
            return;
        }
        if let Some((mark, length)) = self.marks.take() {
            self.pass(mark, length);
        }
        match letter {
            '`' | '~' => self.marks = Some((letter, 1)),
            '\n' => {
                // A backtick that never closes ends with its paragraph.
                if !self.words {
                    self.span = None;
                }
                (self.words, self.opening) = (false, false);
            }
            ' ' | '\t' | '\r' | '>' | '-' | '*' | '+' | '.' | '0'..='9' => {}
            _ => self.words = true,
        }
    }

    fn pass(&mut self, mark: char, length: usize) {
        let first = !self.words && self.span.is_none();
        self.words = true;
        match self.block {
            // Backticks on the line that opens it: it was only a word of code.
            Some(('`', _)) if self.opening && mark == '`' => self.block = None,
            Some((opened, least)) => {
                if first && mark == opened && length >= least {
                    self.block = None;
                }
            }
            None if first && length >= 3 => {
                (self.block, self.opening) = (Some((mark, length)), true);
            }
            None if mark == '`' => match self.span {
                Some(open) if open == length => self.span = None,
                Some(_) => {}
                None => self.span = Some(length),
            },
            None => {}
        }
    }
}

/// Pictures, and the letters that only change how one looks. Signs that people
/// use as text, like arrows, stars and check marks, stay.
fn is_emoji(letter: char) -> bool {
    matches!(
        u32::from(letter),
        0x1F000..=0x1FAFF
            | 0x2600..=0x2604
            | 0x2607..=0x260F
            | 0x2613..=0x2653
            | 0x2670..=0x26FF
            | 0x231A | 0x231B | 0x2328 | 0x23CF
            | 0x23E9..=0x23F3
            | 0x23F8..=0x23FA
            | 0x25FD | 0x25FE
            | 0x2702 | 0x2705
            | 0x2708..=0x270D
            | 0x270F | 0x2712 | 0x271D | 0x2721 | 0x2728
            | 0x2733 | 0x2734 | 0x2744 | 0x2747 | 0x274C | 0x274E
            | 0x2753..=0x2755
            | 0x2757 | 0x2763 | 0x2764
            | 0x2795..=0x2797
            | 0x27B0 | 0x27BF
            | 0x2B1B | 0x2B1C | 0x2B50 | 0x2B55
            | 0x3030 | 0x303D | 0x3297 | 0x3299
            | 0x20E3
            | 0xFE0F
            | 0xE0020..=0xE007F
    )
}

#[cfg(test)]
mod tests {
    use super::{Sieve, without};

    #[test]
    fn pictures_go_and_the_text_stays_tidy() {
        for (text, expected) in [
            ("🚀 Done", "Done"),
            ("- ✅ One\n- ❌ Two", "- One\n- Two"),
            ("## 🎉 Ready", "## Ready"),
            ("It works 🎉!", "It works !"),
            ("a 👩‍👩‍👧 b", "a b"),
            ("🇮🇳 and 🏴󠁧󠁢󠁥󠁮󠁧󠁿 and 👍🏽", "and and "),
            ("1️⃣ First", "1 First"),
            ("⚠️ Careful", "Careful"),
            (
                "a → b, ✓ yes, ★ 4, café, 日本",
                "a → b, ✓ yes, ★ 4, café, 日本",
            ),
            // The joiner is part of how this is written.
            ("क्‍ष", "क्‍ष"),
        ] {
            assert_eq!(without(text), expected, "{text}");
        }
    }

    #[test]
    fn code_keeps_them() {
        for text in [
            "```js\nsay('🚀')\n```\n",
            "- like this:\n  ```\n  🚀\n  ```\n",
            "~~~\n🚀 ``` 🚀\n~~~\n",
            "````\n```\n🚀\n```\n🚀\n````\n",
            "Use `🚀` or ``a ` 🚀``.",
        ] {
            assert_eq!(without(text), text);
        }
        for (text, expected) in [
            ("```\n🚀\n```\n🚀 a", "```\n🚀\n```\na"),
            ("`a` 🚀 b", "`a` b"),
            ("```a``` 🚀 b", "```a``` b"),
            ("one ` only\n\n🚀 b", "one ` only\n\nb"),
        ] {
            assert_eq!(without(text), expected, "{text}");
        }
    }

    #[test]
    fn it_doesnt_matter_how_the_text_is_cut() {
        let text = "🚀 a\n```\n🚀\n```\n- 👩‍👩‍👧 `🚀` 1️⃣ b\n";
        let mut sieve = Sieve::default();
        let letters = text.chars().map(|letter| sieve.sift(&letter.to_string()));
        assert_eq!(letters.collect::<String>(), without(text));
    }
}
