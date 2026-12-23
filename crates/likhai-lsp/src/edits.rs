//! Turns the edits of a server, which count lines and columns, into changes in bytes.

use std::fmt;
use std::ops;
use std::path::PathBuf;

use lsp_types::{
    DocumentChangeOperation, DocumentChanges, OneOf, Position, PositionEncodingKind, Range,
    ResourceOp, ServerCapabilities, TextDocumentEdit, TextEdit, Uri, WorkspaceEdit,
};

use crate::uri::uri_to_path;

/// What a server counts columns in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Encoding {
    Utf8,
    /// What every server uses unless it agreed on something else.
    #[default]
    Utf16,
}

impl Encoding {
    pub(crate) fn picked_by(server: &ServerCapabilities) -> Self {
        if server.position_encoding == Some(PositionEncodingKind::UTF8) {
            Self::Utf8
        } else {
            Self::Utf16
        }
    }

    fn width(self, c: char) -> usize {
        match self {
            Self::Utf8 => c.len_utf8(),
            Self::Utf16 => c.len_utf16(),
        }
    }
}

/// Finds the way between positions and bytes in one text.
///
/// Making one reads the whole text, so keep it for as long as the text stays the same.
pub struct Lines<'a> {
    text: &'a str,
    encoding: Encoding,
    starts: Vec<usize>,
}

impl<'a> Lines<'a> {
    pub fn new(text: &'a str, encoding: Encoding) -> Self {
        let bytes = text.as_bytes();
        let ends_line = |at: usize| match bytes[at] {
            b'\n' => true,
            // LSP counts this as a line end even when it is alone.
            b'\r' => bytes.get(at + 1) != Some(&b'\n'),
            _ => false,
        };
        let ends = (0..bytes.len()).filter(|&at| ends_line(at));
        Self {
            text,
            encoding,
            starts: std::iter::once(0).chain(ends.map(|at| at + 1)).collect(),
        }
    }

    /// The byte a position stands for. One past the end of its line or of the file means
    /// that end, and one inside a character means its start.
    pub fn offset(&self, position: Position) -> usize {
        let Some(line) = self.line(position.line as usize) else {
            return self.text.len();
        };
        let mut left = position.character as usize;
        let mut at = line.start;
        for c in self.text[line].chars() {
            let width = self.encoding.width(c);
            if width > left {
                break;
            }
            left -= width;
            at += c.len_utf8();
        }
        at
    }

    /// The position of a byte. Between the two halves of a CRLF there is none, so that
    /// gives the end of the line.
    pub fn position(&self, offset: usize) -> Position {
        let offset = self.text.floor_char_boundary(offset);
        let number = self.starts.partition_point(|&start| start <= offset) - 1;
        let line = self.line(number).unwrap_or(offset..offset);
        let before = &self.text[line.start..offset.min(line.end)];
        let column: usize = before.chars().map(|c| self.encoding.width(c)).sum();
        Position::new(number as u32, column as u32)
    }

    /// Like [`offset`](Self::offset), for both ends. A range written backwards is turned around.
    pub fn range(&self, range: Range) -> ops::Range<usize> {
        let (start, end) = (self.offset(range.start), self.offset(range.end));
        start.min(end)..start.max(end)
    }

    /// A line without its line end.
    fn line(&self, number: usize) -> Option<ops::Range<usize>> {
        let start = *self.starts.get(number)?;
        let end = self.starts.get(number + 1).copied();
        let line = &self.text[start..end.unwrap_or(self.text.len())];
        let line = line.strip_suffix('\n').unwrap_or(line);
        let line = line.strip_suffix('\r').unwrap_or(line);
        Some(start..start + line.len())
    }
}

/// Puts `text` in place of a range of bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextChange {
    pub range: ops::Range<usize>,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditError {
    /// Two changes want the same part of the text.
    Overlap,
    /// A change doesn't fit the text. It was probably made for another one.
    OutOfText,
    /// The server made the edit for another version of the file.
    Outdated { path: PathBuf },
    /// The address isn't one of a file on this computer.
    NotAFile(String),
}

impl fmt::Display for EditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Overlap => f.write_str("two of the edits overlap"),
            Self::OutOfText => f.write_str("an edit doesn't fit the text"),
            Self::Outdated { path } => {
                write!(f, "{} has changed since the edit was made", path.display())
            }
            Self::NotAFile(address) => write!(f, "{address} is not a file"),
        }
    }
}

impl std::error::Error for EditError {}

/// The changes a list of edits makes to a text.
pub fn changes(edits: &[TextEdit], lines: &Lines<'_>) -> Vec<TextChange> {
    let change = |edit: &TextEdit| TextChange {
        range: lines.range(edit.range),
        text: edit.new_text.clone(),
    };
    edits.iter().map(change).collect()
}

/// Makes all the changes at once: each one's range is in the text as it is now. Texts
/// inserted at the same place keep their order.
pub fn apply(text: &str, changes: &[TextChange]) -> Result<String, EditError> {
    let mut result = String::with_capacity(text.len());
    let mut done = 0;
    for change in in_order(text, changes)? {
        result.push_str(&text[done..change.range.start]);
        result.push_str(&change.text);
        done = change.range.end;
    }
    result.push_str(&text[done..]);
    Ok(result)
}

/// The changes from the top down, if they can all be made.
fn in_order<'a>(text: &str, changes: &'a [TextChange]) -> Result<Vec<&'a TextChange>, EditError> {
    if changes
        .iter()
        .any(|it| text.get(it.range.clone()).is_none())
    {
        return Err(EditError::OutOfText);
    }
    let mut sorted: Vec<&TextChange> = changes.iter().collect();
    // The end counts too, so that an insertion comes before what is replaced right after it.
    sorted.sort_by_key(|change| (change.range.start, change.range.end));
    let overlap = |pair: &[&TextChange]| pair[1].range.start < pair[0].range.end;
    if sorted.windows(2).any(overlap) {
        return Err(EditError::Overlap);
    }
    Ok(sorted)
}

/// One step of an edit to the whole project. The steps have to be done in order.
#[derive(Debug, Clone, PartialEq)]
pub enum FileChange {
    Edit(FileEdit),
    Create {
        path: PathBuf,
        if_exists: IfExists,
    },
    Rename {
        from: PathBuf,
        to: PathBuf,
        if_exists: IfExists,
    },
    Delete {
        path: PathBuf,
        /// Whether a folder may be deleted along with what is in it.
        recursive: bool,
        /// Whether it is fine if there is nothing to delete.
        ignore_missing: bool,
    },
}

/// What to do when there already is a file where a new one should go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IfExists {
    Fail,
    Overwrite,
    /// Leave everything as it is.
    Skip,
}

impl IfExists {
    fn new(overwrite: Option<bool>, ignore: Option<bool>) -> Self {
        // LSP says that overwriting wins if a server asks for both.
        match (overwrite, ignore) {
            (Some(true), _) => Self::Overwrite,
            (_, Some(true)) => Self::Skip,
            _ => Self::Fail,
        }
    }
}

/// The edits to one file, which can only be placed once its text is there.
#[derive(Debug, Clone, PartialEq)]
pub struct FileEdit {
    pub path: PathBuf,
    /// The version the server made them for, if it knows the file as an open one.
    pub version: Option<i32>,
    pub edits: Vec<TextEdit>,
}

impl FileEdit {
    /// The changes to make to the file. `open` is the version the server was last told, or
    /// `None` if the file isn't open.
    ///
    /// Get the changes of every file before making the first one, so that an edit that
    /// can't be made leaves nothing half done.
    pub fn changes(
        &self,
        text: &str,
        open: Option<i32>,
        encoding: Encoding,
    ) -> Result<Vec<TextChange>, EditError> {
        if self.version.is_some() && self.version != open {
            return Err(EditError::Outdated {
                path: self.path.clone(),
            });
        }
        let changes = changes(&self.edits, &Lines::new(text, encoding));
        in_order(text, &changes)?;
        Ok(changes)
    }
}

/// Reads an edit that may touch many files.
pub fn workspace(edit: &WorkspaceEdit) -> Result<Vec<FileChange>, EditError> {
    let mut found = Vec::new();
    // A server that sends both means the same by them, but only this one has versions.
    match &edit.document_changes {
        Some(DocumentChanges::Edits(edits)) => {
            for edit in edits {
                add(&mut found, document(edit)?);
            }
        }
        Some(DocumentChanges::Operations(operations)) => {
            for operation in operations {
                match operation {
                    DocumentChangeOperation::Edit(edit) => add(&mut found, document(edit)?),
                    DocumentChangeOperation::Op(operation) => found.push(resource(operation)?),
                }
            }
        }
        None => {
            let mut files: Vec<_> = edit.changes.iter().flatten().collect();
            // A map has no order of its own, and it shouldn't be another one every time.
            files.sort_by_key(|(uri, _)| uri.as_str());
            for (uri, edits) in files {
                let edit = FileEdit {
                    path: path(uri)?,
                    version: None,
                    edits: edits.clone(),
                };
                add(&mut found, edit);
            }
        }
    }
    Ok(found)
}

/// Edits to the same file all count from the same text, so they have to stay together.
fn add(found: &mut Vec<FileChange>, edit: FileEdit) {
    let earlier = found
        .iter_mut()
        .rev()
        // What comes after a file was moved can't be done before that.
        .map_while(|change| match change {
            FileChange::Edit(edit) => Some(edit),
            _ => None,
        })
        .find(|earlier| earlier.path == edit.path && earlier.version == edit.version);
    match earlier {
        Some(earlier) => earlier.edits.extend(edit.edits),
        None => found.push(FileChange::Edit(edit)),
    }
}

fn document(edit: &TextDocumentEdit) -> Result<FileEdit, EditError> {
    let text_edit = |edit: &OneOf<TextEdit, _>| match edit {
        OneOf::Left(edit) => edit.clone(),
        OneOf::Right(lsp_types::AnnotatedTextEdit { text_edit, .. }) => text_edit.clone(),
    };
    Ok(FileEdit {
        path: path(&edit.text_document.uri)?,
        version: edit.text_document.version,
        edits: edit.edits.iter().map(text_edit).collect(),
    })
}

fn resource(operation: &ResourceOp) -> Result<FileChange, EditError> {
    Ok(match operation {
        ResourceOp::Create(create) => {
            let options = create.options.as_ref();
            FileChange::Create {
                path: path(&create.uri)?,
                if_exists: IfExists::new(
                    options.and_then(|it| it.overwrite),
                    options.and_then(|it| it.ignore_if_exists),
                ),
            }
        }
        ResourceOp::Rename(rename) => {
            let options = rename.options.as_ref();
            FileChange::Rename {
                from: path(&rename.old_uri)?,
                to: path(&rename.new_uri)?,
                if_exists: IfExists::new(
                    options.and_then(|it| it.overwrite),
                    options.and_then(|it| it.ignore_if_exists),
                ),
            }
        }
        ResourceOp::Delete(delete) => {
            let options = delete.options.as_ref();
            FileChange::Delete {
                path: path(&delete.uri)?,
                recursive: options.and_then(|it| it.recursive).unwrap_or(false),
                ignore_missing: options
                    .and_then(|it| it.ignore_if_not_exists)
                    .unwrap_or(false),
            }
        }
    })
}

fn path(uri: &Uri) -> Result<PathBuf, EditError> {
    uri_to_path(uri).ok_or_else(|| EditError::NotAFile(uri.as_str().into()))
}

#[cfg(test)]
mod tests;
