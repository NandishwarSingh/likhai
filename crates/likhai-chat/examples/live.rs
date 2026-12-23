//! Checks a chat against the real Claude Code and agentNet.
//!
//! `cargo run -p likhai-chat --example live -- <claude> <mcp.json> <folder>`
//!
//! Sends messages, allows one command and refuses another, has the boss queue
//! an agentNet task and hear how it went, then kills the process and carries
//! on with the same chat.

use std::{
    path::PathBuf,
    sync::mpsc::{Receiver, channel},
    time::{Duration, Instant},
};

use likhai_chat::{Answer, Chat, Event, Options};

struct Live {
    chat: Chat,
    events: Receiver<Event>,
    session: String,
    deltas: usize,
}

impl Live {
    fn start(options: &Options) -> anyhow::Result<Self> {
        let (sender, events) = channel();
        let chat = Chat::start(options, move |event| {
            let _ = sender.send(event);
        })?;
        Ok(Self {
            chat,
            events,
            session: String::new(),
            deltas: 0,
        })
    }

    /// Runs one turn and returns what the boss said in it. Commands with
    /// "refuse" in them are refused, everything else is allowed.
    fn turn(&mut self, limit: Duration) -> anyhow::Result<String> {
        let begun = Instant::now();
        let mut first = None;
        loop {
            let left = limit.saturating_sub(begun.elapsed());
            match self.events.recv_timeout(left)? {
                Event::Started { session, model } => {
                    if self.session.is_empty() {
                        println!("  session {session} on {model}");
                    }
                    self.session = session;
                }
                Event::TextDelta(_) => {
                    first.get_or_insert_with(|| begun.elapsed());
                    self.deltas += 1;
                }
                Event::Permission(p) => {
                    let refuse = p.input.to_string().contains("refuse");
                    println!(
                        "  asked for {} {} -> {}",
                        p.tool,
                        p.input,
                        if refuse { "refused" } else { "allowed" }
                    );
                    let answer = if refuse {
                        Answer::Deny("Not this one.".into())
                    } else {
                        Answer::Allow
                    };
                    self.chat.answer_permission(&p.request, &answer);
                }
                Event::ToolUse { name, .. } => println!("  tool {name}"),
                Event::Done { text, is_error, .. } => {
                    anyhow::ensure!(!is_error, "the turn failed: {text}");
                    println!(
                        "  {:.1} s, first words after {:.1} s: {}",
                        begun.elapsed().as_secs_f32(),
                        first.unwrap_or_default().as_secs_f32(),
                        text.replace('\n', " ")
                    );
                    return Ok(text);
                }
                Event::Stopped { code, stderr } => {
                    anyhow::bail!("the chat stopped ({code:?}): {stderr}")
                }
                _ => {}
            }
        }
    }

    fn say(&mut self, text: &str) -> anyhow::Result<String> {
        println!("> {text}");
        self.chat.send(text, &[]);
        self.turn(Duration::from_secs(120))
    }
}

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args_os().skip(1).map(PathBuf::from);
    let (Some(program), Some(mcp), Some(folder)) = (args.next(), args.next(), args.next()) else {
        anyhow::bail!("usage: live <claude> <mcp.json> <folder>");
    };
    let mut options = Options {
        program,
        folder: folder.clone(),
        mcp_config: Some(mcp),
        allowed_tools: vec!["mcp__agentNet".into(), "Monitor".into()],
        model: Some("haiku".into()),
        extra_args: ["--permission-mode", "manual", "--setting-sources", ""]
            .map(String::from)
            .to_vec(),
        ..Options::default()
    };
    let mut live = Live::start(&options)?;
    live.say("Remember the word marigold. Reply with only: ok")?;
    live.say("Run these two commands with Bash, one at a time: `touch allowed.txt` and `touch refuse.txt`. If one is refused, go on. Then say which files you made.")?;
    anyhow::ensure!(
        folder.join("allowed.txt").exists(),
        "the allowed command didn't run"
    );
    anyhow::ensure!(
        !folder.join("refuse.txt").exists(),
        "the refused command ran"
    );
    live.say(&format!(
        "Start a Monitor on `agentNet events` with a timeout of 10 minutes. Then queue one agentNet task: repo {}, effort low, instructions \"Add a file named hello.txt holding the word hello. Nothing else.\", test \"grep -q hello hello.txt\". End your turn after queueing. When an event says that task passed or failed, reply with one line starting RESULT: and the task's number and outcome.",
        folder.display()
    ))?;
    let begun = Instant::now();
    loop {
        let text = live.turn(Duration::from_secs(600))?;
        if text.contains("RESULT:") {
            println!(
                "  heard the result after {:.0} s",
                begun.elapsed().as_secs_f32()
            );
            break;
        }
    }
    anyhow::ensure!(live.deltas > 0, "nothing was streamed");
    let status = std::process::Command::new("/bin/kill")
        .args(["-9", &live.chat.process_id().to_string()])
        .status()?;
    anyhow::ensure!(status.success());
    while !matches!(
        live.events.recv_timeout(Duration::from_secs(5))?,
        Event::Stopped { .. }
    ) {}
    println!("killed, carrying on with {}", live.session);
    options.resume = Some(live.session.clone());
    let mut live = Live::start(&options)?;
    let word = live.say("Which word did I ask you to remember? Reply with only the word.")?;
    anyhow::ensure!(
        word.to_lowercase().contains("marigold"),
        "it forgot: {word}"
    );
    println!("all good");
    Ok(())
}
