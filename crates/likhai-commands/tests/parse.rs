//! Types whole files one letter at a time and checks that the menu stays shut.

use likhai_commands::parse::{Command, Name, Place, command_at, run};

/// What the menu makes of every state a file goes through while it's typed.
///
/// The syntax tree may lag behind, so no answer may depend on it: every line is
/// tried both as code and as a comment.
fn assert_stays_quiet(language: &str, text: &str) {
    for (number, line) in text.lines().enumerate() {
        let ends = (0..=line.len()).filter(|end| line.is_char_boundary(*end));
        for end in ends {
            for place in [Place::Code, Place::Comment, Place::String] {
                let typed = &line[..end];
                let at = format!("{language} line {}: {typed:?} {place:?}", number + 1);
                assert_eq!(command_at(typed, end, language, place), None, "{at}");
                assert_eq!(command_at(line, end, language, place), None, "{at}");
                assert_eq!(run(typed, language, place), None, "{at}");
            }
        }
    }
}

fn assert_file_stays_quiet(language: &str, text: &str) {
    assert!(text.lines().count() >= 60, "{language}");
    // The file has to hold the lines that look most like a command.
    for name in Name::ALL {
        let line = format!("#{}", name.word());
        assert!(text.lines().any(|l| l.trim() == line), "{language} {line}");
    }
    assert_stays_quiet(language, text);
}

#[test]
fn python_comments_never_open_the_menu() {
    assert_file_stays_quiet("python", include_str!("files/inventory.py"));
}

#[test]
fn markdown_headings_never_open_the_menu() {
    assert_file_stays_quiet("markdown", include_str!("files/guide.md"));
}

#[test]
fn css_ids_and_colours_never_open_the_menu() {
    assert_file_stays_quiet("css", include_str!("files/shop.css"));
}

#[test]
fn c_directives_never_open_the_menu() {
    assert_file_stays_quiet("c", include_str!("files/model.c"));
    assert_file_stays_quiet("cpp", include_str!("files/model.c"));
}

#[test]
fn other_languages_stay_quiet_too() {
    for (language, text) in [
        (
            "bash",
            "#!/bin/sh\n#!fix\n#fix the path\n  #explain\n#model\n# fix",
        ),
        (
            "yaml",
            "#fix\nkey: value #fix\n  #model: big\n#explain it\n- '#fff'",
        ),
        ("toml", "#model = \"x\"\n#fix\n[a] #explain\n# fix"),
        ("make", "#fix\n\t#explain\nall: #model\n#model"),
        (
            "html",
            "<a href=\"#fix\">\n<style>\n#fix {\n#model,\n&#35;\n#explain",
        ),
        (
            "javascript",
            "#model = null;\n  #fix() {\n#explain;\n#f\n#!/usr/bin/env node",
        ),
        ("typescript", "  #model: Model;\n  #fix = 1"),
        (
            "rust",
            "#[derive(Debug)]\n#![allow(x)]\n#\n#!fix\n##fix\n# [fix]\nr#fix\nlet a = \"#fix\";",
        ),
        (
            "go",
            "// #fix\nurl := \"https://a.b/#fix\"\nhttps://a.b/#fix",
        ),
        ("text", "#fix\n#explain why\n#model"),
        ("something new", "#fix\n#explain why\n#model"),
    ] {
        assert_stays_quiet(language, text);
    }
}

const LANGUAGES: [&str; 20] = [
    "rust",
    "typescript",
    "tsx",
    "javascript",
    "html",
    "css",
    "java",
    "python",
    "json",
    "markdown",
    "c",
    "cpp",
    "go",
    "zig",
    "toml",
    "yaml",
    "bash",
    "diff",
    "make",
    "text",
];

#[test]
fn the_marked_form_works_in_every_language() {
    for language in LANGUAGES {
        let place = match language {
            "python" | "toml" | "yaml" | "bash" | "make" => Place::Comment,
            _ => Place::Code,
        };
        let run = |line: &str| run(line, language, place);
        assert_eq!(
            run("  #fix! make this handle an empty list"),
            Some(Command::Fix("make this handle an empty list".into())),
            "{language}"
        );
        assert_eq!(run("#explain!"), Some(Command::Explain(String::new())));
        assert_eq!(run("\t#model!\r\n"), Some(Command::Model(None)));
        assert_eq!(
            run("#model!  haiku "),
            Some(Command::Model(Some("haiku".into())))
        );

        let menu = |line: &str| command_at(line, line.len(), language, place);
        let typed = menu("  #fix!").expect(language);
        assert_eq!((typed.matches, typed.range), (vec![Name::Fix], 2..7));
        assert_eq!(menu("#fix! make").unwrap().range, 0..5);
        for quiet in ["#fi!", "#!", "#fix!!", "#fix!important", "x #fix!"] {
            assert_eq!(menu(quiet), None, "{language} {quiet}");
        }
    }
}

#[test]
fn the_short_form_works_where_hash_means_nothing() {
    for language in ["rust", "go", "java", "json", "zig"] {
        let menu = |line: &str| {
            command_at(line, line.len(), language, Place::Code).map(|typed| typed.matches)
        };
        for quiet in [
            "#",
            "#fixed",
            "#fix_it",
            "#fix(a)",
            "#explain,",
            "#f x",
            "#e.",
            "#Fix",
        ] {
            assert_eq!(menu(quiet), None, "{language} {quiet}");
        }
        for (name, word) in Name::ALL.map(|name| (name, name.word())) {
            for end in 1..=word.len() {
                let line = format!("    #{}", &word[..end]);
                assert_eq!(menu(&line), Some(vec![name]), "{language} {line}");
            }
            assert_eq!(menu(&format!("#{word} é")), Some(vec![name]));
        }
        assert_eq!(
            run("#fix make this handle an empty list", language, Place::Code),
            Some(Command::Fix("make this handle an empty list".into()))
        );
        assert_eq!(run("#fi", language, Place::Code), None, "not finished");
        assert_eq!(run("#fix", language, Place::Comment), None);
        assert_eq!(run("#fix!", language, Place::String), None);
    }
}

#[test]
fn the_cursor_has_to_be_in_the_command() {
    let at = |cursor| command_at("  #fix é", cursor, "rust", Place::Code).is_some();
    assert!(!at(0) && !at(2), "before the #");
    assert!(at(3) && at(6) && at(9));
    assert!(!at(8), "inside a letter");
    assert!(!at(50), "past the end");
}

#[test]
fn whatever_runs_was_in_the_menu() {
    for line in [
        "#fix",
        "#fix! a",
        "  #model haiku",
        "#explain \t",
        "#e",
        "#model!\n",
    ] {
        for language in LANGUAGES {
            if run(line, language, Place::Code).is_some() {
                let end = line.trim_end().len();
                let typed = command_at(line, end, language, Place::Code);
                assert_eq!(typed.map(|t| t.matches.len()), Some(1), "{line}");
            }
        }
    }
}
