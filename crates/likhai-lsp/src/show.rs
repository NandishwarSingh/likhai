//! Turns what a server knows about the code into something to show.

use std::collections::HashSet;
use std::ops;
use std::path::PathBuf;

use lsp_types::{
    Diagnostic, DiagnosticSeverity, DiagnosticTag, Documentation, GotoDefinitionResponse, Hover,
    HoverContents, Location, MarkedString, MarkupContent, MarkupKind, NumberOrString,
    ParameterLabel, Range, SignatureHelp, SignatureInformation, Uri,
};

use crate::edits::{Encoding, Lines};
use crate::uri::uri_to_path;

/// A hover as Markdown, or `None` if there is nothing in it.
pub fn hover(hover: &Hover) -> Option<String> {
    let parts = match &hover.contents {
        HoverContents::Scalar(part) => vec![marked(part)],
        HoverContents::Array(parts) => parts.iter().map(marked).collect(),
        HoverContents::Markup(content) => vec![markup(content)],
    };
    join(parts)
}

/// The documentation of a completion or a signature as Markdown.
pub fn documentation(documentation: &Documentation) -> String {
    match documentation {
        Documentation::String(text) => plain(text),
        Documentation::MarkupContent(content) => markup(content),
    }
}

/// The signature being filled in as Markdown, with the current parameter in bold, or `None`
/// if there is nothing to show.
pub fn signature(help: &SignatureHelp) -> Option<String> {
    let active = help.active_signature.unwrap_or(0) as usize;
    let signature = help.signatures.get(active).or(help.signatures.first())?;
    // One past the last means that there are too many arguments, so none is the current one.
    let number = signature.active_parameter.or(help.active_parameter);
    let number = number.unwrap_or(0) as usize;
    let parameter = signature.parameters.iter().flatten().nth(number);

    let label = &signature.label;
    let label = match parameter_range(signature, number) {
        Some(range) => format!(
            "{}**{}**{}",
            plain(&label[..range.start]),
            plain(&label[range.clone()]),
            plain(&label[range.end..])
        ),
        None => plain(label),
    };
    let about = [
        parameter.and_then(|parameter| parameter.documentation.as_ref()),
        signature.documentation.as_ref(),
    ];
    let mut parts = vec![label];
    parts.extend(about.into_iter().flatten().map(documentation));
    join(parts)
}

/// Where a parameter is in the label of its signature.
fn parameter_range(signature: &SignatureInformation, number: usize) -> Option<ops::Range<usize>> {
    let label = &signature.label;
    let parameters = signature.parameters.as_ref()?;
    let range = match &parameters.get(number)?.label {
        ParameterLabel::LabelOffsets([start, end]) => {
            // These count in UTF-16 whatever the positions count in.
            let offset = |units: u32| {
                let mut left = units as usize;
                let fits = |c: &char| {
                    let fits = c.len_utf16() <= left;
                    left = left.saturating_sub(c.len_utf16());
                    fits
                };
                label.chars().take_while(fits).map(char::len_utf8).sum()
            };
            offset(*start)..offset(*end)
        }
        ParameterLabel::Simple(_) => {
            // A short name can also be a part of what comes before it.
            let mut range = 0..label.find('(').map_or(0, |at| at + 1);
            for parameter in &parameters[..=number] {
                let ParameterLabel::Simple(name) = &parameter.label else {
                    return None;
                };
                let start = range.end + label[range.end..].find(name.as_str())?;
                range = start..start + name.len();
            }
            range
        }
    };
    // Markdown has no bold text that starts or ends with a space.
    let text = label.get(range.clone())?;
    let start = range.end - text.trim_start().len();
    let range = start..start + text.trim().len();
    (!range.is_empty()).then_some(range)
}

fn join(mut parts: Vec<String>) -> Option<String> {
    parts.retain(|part| !part.trim().is_empty());
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

fn marked(part: &MarkedString) -> String {
    match part {
        MarkedString::String(markdown) => markdown.clone(),
        MarkedString::LanguageString(code) if code.value.trim().is_empty() => String::new(),
        MarkedString::LanguageString(code) => {
            // Code can have a fence of its own, for example in a doc comment.
            let ticks = code.value.split(|c| c != '`').map(str::len).max();
            let fence = "`".repeat(ticks.unwrap_or(0).max(2) + 1);
            let value = code.value.trim_end_matches(['\n', '\r']);
            format!("{fence}{}\n{value}\n{fence}", code.language)
        }
    }
}

fn markup(content: &MarkupContent) -> String {
    match content.kind {
        MarkupKind::Markdown => content.value.clone(),
        MarkupKind::PlainText => plain(&content.value),
    }
}

/// Markdown that shows this text as it is.
fn plain(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    for line in text.lines() {
        if !result.is_empty() {
            // Two spaces keep the line break.
            result.push_str("  \n");
        }
        let body = line.trim_start_matches([' ', '\t']);
        for c in line[..line.len() - body.len()].chars() {
            // Ordinary spaces here would vanish or make it a block of code.
            result.push_str(if c == '\t' {
                "\u{a0}\u{a0}\u{a0}\u{a0}"
            } else {
                "\u{a0}"
            });
        }
        let digits = body.len() - body.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        for (at, c) in body.char_indices() {
            let starts_list = c == '.' && at == digits && at > 0;
            if starts_list || "\\`*_{}[]()#+-!~<>&|=$".contains(c) {
                result.push('\\');
            }
            result.push(c);
        }
    }
    result
}

/// Somewhere in the code. [`Lines`] turns the range into bytes once the text is there.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Place {
    pub uri: Uri,
    /// `None` for what isn't a file, such as a class inside a jar.
    pub path: Option<PathBuf>,
    pub range: Range,
}

impl Place {
    fn new(uri: &Uri, range: Range) -> Self {
        Self {
            uri: uri.clone(),
            path: uri_to_path(uri),
            range,
        }
    }

    /// Where it is in the text of its file, in bytes.
    pub fn in_text(&self, text: &str, encoding: Encoding) -> ops::Range<usize> {
        Lines::new(text, encoding).range(self.range)
    }
}

/// Where something is defined, each place once, in the order the server gave.
pub fn definition(response: &GotoDefinitionResponse) -> Vec<Place> {
    let place = |location: &Location| Place::new(&location.uri, location.range);
    let mut places: Vec<Place> = match response {
        GotoDefinitionResponse::Scalar(location) => vec![place(location)],
        GotoDefinitionResponse::Array(locations) => locations.iter().map(place).collect(),
        GotoDefinitionResponse::Link(links) => links
            .iter()
            // The name of the thing, and not all of its body.
            .map(|link| Place::new(&link.target_uri, link.target_selection_range))
            .collect(),
    };
    let mut seen = HashSet::new();
    places.retain(|place| {
        // The same file can have its address escaped in two ways.
        let file = place.path.clone();
        let file = file.unwrap_or_else(|| place.uri.as_str().into());
        let Range { start, end } = place.range;
        seen.insert((file, start.line, start.character, end.line, end.character))
    });
    places
}

/// The worst comes first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Severity {
    Error,
    Warning,
    Info,
    Hint,
}

/// An error, a warning or a hint, ready to be listed and underlined.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    /// [`Lines`] turns it into bytes.
    pub range: Range,
    pub severity: Severity,
    pub message: String,
    /// Who found it, such as `ts` or `clippy`.
    pub source: Option<String>,
    pub code: Option<String>,
    /// A page that explains the code.
    pub link: Option<Uri>,
    pub related: Vec<Related>,
    /// Code that does nothing, to be drawn faded.
    pub unnecessary: bool,
    /// Something better not used any more, to be struck through.
    pub deprecated: bool,
}

/// Another place that has to do with a problem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Related {
    pub place: Place,
    pub message: String,
}

/// The problems of a file from top to bottom, the worst first where there are several.
pub fn diagnostics(diagnostics: &[Diagnostic]) -> Vec<Problem> {
    let mut problems: Vec<Problem> = diagnostics.iter().map(problem).collect();
    problems.sort_by_key(|problem| (problem.range.start, problem.severity, problem.range.end));
    problems
}

fn problem(diagnostic: &Diagnostic) -> Problem {
    let has = |tag| diagnostic.tags.iter().flatten().any(|it| *it == tag);
    let related = diagnostic.related_information.iter().flatten();
    Problem {
        range: diagnostic.range,
        severity: match diagnostic.severity {
            Some(DiagnosticSeverity::WARNING) => Severity::Warning,
            Some(DiagnosticSeverity::INFORMATION) => Severity::Info,
            Some(DiagnosticSeverity::HINT) => Severity::Hint,
            // Without one it is up to the editor, and this can't be overlooked.
            _ => Severity::Error,
        },
        message: diagnostic.message.clone(),
        source: diagnostic.source.clone(),
        code: diagnostic.code.as_ref().map(|code| match code {
            NumberOrString::Number(number) => number.to_string(),
            NumberOrString::String(text) => text.clone(),
        }),
        link: diagnostic
            .code_description
            .as_ref()
            .map(|it| it.href.clone()),
        related: related
            .map(|related| Related {
                place: Place::new(&related.location.uri, related.location.range),
                message: related.message.clone(),
            })
            .collect(),
        unnecessary: has(DiagnosticTag::UNNECESSARY),
        deprecated: has(DiagnosticTag::DEPRECATED),
    }
}

#[cfg(test)]
mod tests;
