//! The same edits on plain text, to compare the editor with.

/// Repeatable numbers without a dependency.
pub struct Random(pub u64);

impl Random {
    pub fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 % n as u64).unwrap_or(0)
    }
}

pub struct Model {
    pub text: String,
    pub cursor: usize,
}

impl Model {
    pub fn insert(&mut self, s: &str) {
        self.text.insert_str(self.cursor, s);
        self.cursor += s.len();
    }

    pub fn line_start(&self) -> usize {
        self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1)
    }

    pub fn line_end(&self) -> usize {
        self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |i| self.cursor + i)
    }

    /// Before the first letter an empty line appears above, and the text
    /// stays in its column. Otherwise the new line goes in as far as this one,
    /// or as the next if that's further in, or a step more after an opening
    /// bracket. Between two brackets it opens a line for what goes in them.
    pub fn enter(&mut self) {
        const STEP: usize = 4;
        let indent = |line: &str| line.len() - line.trim_start_matches(' ').len();
        let line = &self.text[self.line_start()..self.line_end()];
        let column = self.cursor - self.line_start();
        if column <= indent(line) && column < line.len() {
            self.text.insert(self.line_start(), '\n');
            self.cursor += 1;
            return;
        }
        let (before, after) = line.split_at(column);
        let this = indent(line);
        let pair = ["()", "[]", "{}"]
            .iter()
            .any(|pair| before.ends_with(&pair[..1]) && after.starts_with(&pair[1..]));
        if pair {
            self.insert(&format!("\n{}", " ".repeat(this + STEP)));
            let end = format!("\n{}", " ".repeat(this));
            self.text.insert_str(self.cursor, &end);
            return;
        }
        let next = self.text[self.line_end()..]
            .strip_prefix('\n')
            .and_then(|rest| rest.lines().next())
            .map_or(0, indent);
        let spaces = if next > this {
            next
        } else if before.trim_end().ends_with(['(', '[', '{']) {
            this + STEP
        } else {
            this
        };
        self.insert(&format!("\n{}", " ".repeat(spaces)));
    }
}
