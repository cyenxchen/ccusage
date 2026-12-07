use std::path::PathBuf;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum RemoteAgent {
    Claude,
    Codex,
}

impl RemoteAgent {
    pub const ALL: [Self; 2] = [Self::Claude, Self::Codex];

    pub fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|agent| agent.name() == value)
    }
}

/// A `--host-dir <host>:<agent>=<path>[,<path>]` override of an agent's remote data directories.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostDir {
    pub host: String,
    pub agent: RemoteAgent,
    /// Remote paths, absolute or relative to the remote home directory.
    pub paths: Vec<String>,
}

impl HostDir {
    pub fn parse(value: &str) -> Result<Self, String> {
        let invalid = || {
            format!(
                "Invalid value for --host-dir: '{value}'. Expected <host>:<agent>=<path>[,<path>] with agent claude or codex"
            )
        };
        let (selector, raw_paths) = value.split_once('=').ok_or_else(invalid)?;
        let (host, agent) = selector.split_once(':').ok_or_else(invalid)?;
        validate_ssh_target(host)?;
        let agent = RemoteAgent::parse(agent).ok_or_else(invalid)?;
        let mut paths = Vec::<String>::new();
        for path in raw_paths
            .split(',')
            .map(str::trim)
            .filter(|path| !path.is_empty())
        {
            let path = normalize_remote_path(path)?;
            if !paths.contains(&path) {
                paths.push(path);
            }
        }
        if paths.is_empty() {
            return Err(invalid());
        }
        Ok(Self {
            host: host.to_string(),
            agent,
            paths,
        })
    }
}

/// Local mirrors of remote data directories, filled by the binary after syncing `--host` targets.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RemoteRoots {
    pub claude: Vec<PathBuf>,
    pub codex: Vec<PathBuf>,
}

impl RemoteRoots {
    pub fn push(&mut self, agent: RemoteAgent, path: PathBuf) {
        match agent {
            RemoteAgent::Claude => self.claude.push(path),
            RemoteAgent::Codex => self.codex.push(path),
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RemoteArgs {
    pub hosts: Vec<String>,
    pub host_dirs: Vec<HostDir>,
    pub no_local: bool,
    pub roots: RemoteRoots,
}

impl RemoteArgs {
    pub fn reads_local(&self) -> bool {
        !self.no_local
    }
}

// NOTE(2026-12-02): rsync splits `<target>:<path>` at the first colon and some versions pass `user@host` to ssh
// as `-l user host`, so neither part may be empty, start with a dash, or contain a colon.
pub fn validate_ssh_target(target: &str) -> Result<(), String> {
    let valid_part = |part: &str| {
        !part.starts_with('-')
            && part.bytes().any(|byte| byte.is_ascii_alphanumeric())
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    };
    let valid = match target.split_once('@') {
        Some((user, host)) => valid_part(user) && valid_part(host),
        None => valid_part(target),
    };
    if valid {
        Ok(())
    } else {
        Err(format!(
            "Invalid host '{target}': use an ssh host alias or user@host made of letters, digits, '.', '_' and '-'; set ports and jump hosts in ~/.ssh/config"
        ))
    }
}

// NOTE(2026-12-02): The remote shell expands rsync source paths, so only characters without shell meaning are
// accepted, and a leading dash would read as an option to the remote rsync.
fn normalize_remote_path(path: &str) -> Result<String, String> {
    let relative = path.strip_prefix("~/").unwrap_or(path);
    let valid = !relative.starts_with('-')
        && relative.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(byte, b'.' | b'_' | b'/' | b'+' | b'@' | b'%' | b'-')
        });
    let relative = relative.trim_end_matches('/');
    if valid && !matches!(relative, "" | "." | "..") {
        Ok(relative.to_string())
    } else {
        Err(format!(
            "Invalid remote path '{path}' for --host-dir: use an absolute path or a path relative to the remote home made of letters, digits and '._/+@%-'"
        ))
    }
}

/// A file-system-safe name for a host's local cache directory.
pub fn host_cache_label(target: &str) -> String {
    target
        .chars()
        .map(|ch| match ch {
            'A'..='Z' => ch.to_ascii_lowercase(),
            'a'..='z' | '0'..='9' | '.' | '_' | '-' => ch,
            _ => '-',
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_dir_parses_agent_and_remote_paths() {
        assert_eq!(
            HostDir::parse("me@build01:claude=/data/claude, ~/.claude/,work/codex").unwrap(),
            HostDir {
                host: "me@build01".into(),
                agent: RemoteAgent::Claude,
                paths: vec!["/data/claude".into(), ".claude".into(), "work/codex".into()],
            }
        );
    }

    #[test]
    fn host_dir_rejects_unknown_agents_and_shell_metacharacters() {
        for value in [
            "devbox:gemini=/data",
            "devbox=/data",
            "devbox:codex=",
            "devbox:codex=/data;rm",
            "devbox:codex=$HOME/x",
            "devbox:codex=a b",
            "devbox:codex=~",
            "-oProxyCommand=x:codex=/data",
        ] {
            assert!(HostDir::parse(value).is_err(), "{value}");
        }
    }

    #[test]
    fn ssh_targets_cannot_smuggle_options_or_paths() {
        for target in ["devbox", "me@build-01.lan", "10.0.0.2"] {
            assert!(validate_ssh_target(target).is_ok(), "{target}");
        }
        for target in ["", "-oProxyCommand=x", "host:path", "a b", "host;id"] {
            assert!(validate_ssh_target(target).is_err(), "{target}");
        }
    }

    #[test]
    fn cache_labels_are_lowercase_path_segments() {
        assert_eq!(host_cache_label("Me@Build01.lan"), "me-build01.lan");
    }

    #[test]
    fn ssh_targets_reject_dot_names_and_option_like_users_or_hosts() {
        for target in [".", "..", "me@-Fconfig", "@host", "me@", "a@b@c", "-@host"] {
            assert!(validate_ssh_target(target).is_err(), "{target}");
        }
    }

    #[test]
    fn host_dir_rejects_paths_that_escape_the_mirror_and_drops_repeats() {
        for value in [
            "devbox:codex=.",
            "devbox:codex=..",
            "devbox:codex=./",
            "devbox:codex=~/..",
            "devbox:codex=/",
            "devbox:codex=//",
            "devbox:codex=-e",
            "devbox:codex=~/--rsh=x",
        ] {
            assert!(HostDir::parse(value).is_err(), "{value}");
        }
        assert_eq!(
            HostDir::parse("devbox:claude=.claude,~/.claude,.claude/")
                .unwrap()
                .paths,
            [".claude"]
        );
    }
}
