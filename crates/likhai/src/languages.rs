//! Which language a file is in, by its name.

use std::path::Path;

/// The highlighter's name for the file's language, or "text".
pub fn of(path: &Path) -> &'static str {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    match name {
        "Makefile" | "makefile" | "GNUmakefile" => return "make",
        "Cargo.lock" => return "toml",
        ".bashrc" | ".zshrc" | ".profile" | ".zprofile" | ".bash_profile" => return "bash",
        _ => {}
    }
    let extension = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match extension.as_str() {
        "rs" => "rust",
        "ts" | "mts" | "cts" => "typescript",
        "tsx" => "tsx",
        "js" | "jsx" | "mjs" | "cjs" => "javascript",
        "html" | "htm" => "html",
        "css" => "css",
        "java" => "java",
        "py" | "pyi" => "python",
        "json" | "jsonc" => "json",
        "md" | "markdown" => "markdown",
        "c" | "h" => "c",
        "cc" | "cpp" | "cxx" | "hpp" | "hh" => "cpp",
        "go" => "go",
        "zig" | "zon" => "zig",
        "toml" => "toml",
        "yml" | "yaml" => "yaml",
        "sh" | "bash" | "zsh" => "bash",
        "diff" | "patch" => "diff",
        "mk" => "make",
        _ => "text",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn goes_by_name_then_extension() {
        for (path, language) in [
            ("src/main.rs", "rust"),
            ("App.TSX", "tsx"),
            ("a/Makefile", "make"),
            ("Cargo.lock", "toml"),
            ("notes", "text"),
            (".gitignore", "text"),
        ] {
            assert_eq!(of(Path::new(path)), language, "{path}");
        }
    }
}
