//! How a chat reaches agentNet's boss: Claude Code with agentNet's tools.

use std::path::{Path, PathBuf};
use std::{env, fs, io};

use likhai_agentnet::find_program;
use likhai_chat::Options;
use serde_json::json;

const INSTRUCTIONS: &str = include_str!("boss.md");

/// The programs and folders on this Mac. Tests put their own here.
#[derive(Debug, Clone, Default)]
pub struct Programs {
    pub claude: Option<PathBuf>,
    pub agentnet: Option<PathBuf>,
    /// Where agentNet keeps its database.
    pub agentnet_home: PathBuf,
    /// Claude Code's own folder, with the conversations in it.
    pub claude_config: PathBuf,
    pub language_servers: LanguageServers,
    pub models: ModelServers,
}

/// Who answers the # commands besides Claude.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ModelServers {
    #[default]
    Nowhere,
    /// OpenRouter with a key from the Keychain, and Ollama or LM Studio.
    Real,
    /// Somewhere else, with keys that are forgotten.
    At { openrouter: String, local: String },
}

/// Where to look for them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum LanguageServers {
    #[default]
    Nowhere,
    /// Like for every other program.
    Installed,
    In(PathBuf),
}

impl Programs {
    pub fn find() -> Self {
        let home = PathBuf::from(env::var_os("HOME").unwrap_or_default());
        let folder = |name: &str, usual: &str| {
            let set = env::var_os(name).filter(|folder| !folder.is_empty());
            set.map_or_else(|| home.join(usual), PathBuf::from)
        };
        Self {
            claude: find_program("claude"),
            agentnet: find_program("agentNet"),
            agentnet_home: folder("AGENTNET_HOME", ".agentnet"),
            claude_config: folder("CLAUDE_CONFIG_DIR", ".claude"),
            language_servers: LanguageServers::Installed,
            models: ModelServers::Real,
        }
    }

    pub fn language_server(&self, name: &str) -> Option<PathBuf> {
        match &self.language_servers {
            LanguageServers::Nowhere => None,
            LanguageServers::Installed => find_program(name),
            LanguageServers::In(folder) => {
                Some(folder.join(name)).filter(|program| program.is_file())
            }
        }
    }

    pub fn database(&self) -> PathBuf {
        self.agentnet_home.join("agentnet.db")
    }

    /// Everything a chat in `root` starts with. None without Claude Code.
    pub fn options(
        &self,
        root: &Path,
        state: &Path,
        resume: Option<String>,
    ) -> io::Result<Option<Options>> {
        let Some(claude) = self.claude.clone() else {
            return Ok(None);
        };
        let mut options = Options {
            program: claude,
            folder: root.to_owned(),
            resume,
            ..Options::default()
        };
        // Without agentNet it's still a chat, only without workers.
        if let Some(agentnet) = &self.agentnet {
            let config = state.join("agentnet-mcp.json");
            write_config(&config, agentnet, &self.agentnet_home)?;
            options.mcp_config = Some(config);
            options.instructions = Some(INSTRUCTIONS.to_owned());
            options.allowed_tools = vec!["mcp__agentNet".into()];
        }
        Ok(Some(options))
    }
}

fn write_config(path: &Path, agentnet: &Path, home: &Path) -> io::Result<()> {
    let config = json!({ "mcpServers": { "agentNet": {
        "command": agentnet,
        "args": ["mcp"],
        "env": { "AGENTNET_HOME": home },
    }}});
    let text = serde_json::to_vec(&config)?;
    if fs::read(path).is_ok_and(|old| old == text) {
        return Ok(());
    }
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder)?;
    }
    fs::write(path, text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chat_has_agentnets_tools_when_it_is_there() {
        let state = tempfile::tempdir().unwrap();
        let root = Path::new("/work/x");
        let mut programs = Programs {
            agentnet_home: "/home/.agentnet".into(),
            ..Programs::default()
        };
        assert!(
            programs
                .options(root, state.path(), None)
                .unwrap()
                .is_none()
        );

        programs.claude = Some("/bin/claude".into());
        let options = programs.options(root, state.path(), None).unwrap().unwrap();
        assert_eq!(options.mcp_config, None);
        assert_eq!(options.instructions, None);

        programs.agentnet = Some("/bin/agentNet".into());
        let options = programs
            .options(root, state.path(), Some("s1".into()))
            .unwrap()
            .unwrap();
        assert_eq!(options.resume.as_deref(), Some("s1"));
        let config = fs::read_to_string(options.mcp_config.unwrap()).unwrap();
        assert!(config.contains("/bin/agentNet") && config.contains("/home/.agentnet"));
    }
}
