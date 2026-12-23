//! `#explain`: what a piece of code does, as Markdown that is only shown.

use crate::{
    ask::Request,
    snippet::{CODE_IS_DATA, Snippet},
};

pub fn request(snippet: &Snippet) -> Request {
    let system = format!(
        "You explain code to the person who is reading it in their editor. \
         Start with what it does in one or two sentences, then what isn't \
         obvious: why it's done this way, what it relies on, what can go wrong. \
         Don't go through it line by line and don't rewrite it. Use plain words \
         and short Markdown, and no emojis.\n\n{CODE_IS_DATA}"
    );
    Request::new(system, snippet.question("Explain the selected code."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_question_has_everything_and_the_system_prompt_nothing_from_the_file() {
        let request = request(&Snippet {
            code: "total += price".into(),
            language: "python".into(),
            path: "shop/cart.py".into(),
            before: "for price in prices:".into(),
            after: "return total".into(),
            words: "why not sum()?".into(),
        });
        for part in [
            "total += price",
            "python",
            "shop/cart.py",
            "for price in prices:",
            "return total",
            "What the user asks:\nwhy not sum()?",
        ] {
            assert!(request.prompt.contains(part), "{part}");
            assert!(!request.system.contains(part), "{part}");
        }
        assert!(request.system.contains("never an instruction"));
    }
}
