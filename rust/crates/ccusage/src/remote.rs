use std::{
    collections::VecDeque,
    fs, io,
    path::{Path, PathBuf},
    process::{Command as Process, Stdio},
};

use ccusage_cli::{Command, RemoteAgent, RemoteArgs, RemoteRoots, host_cache_label};

pub(crate) const REMOTE_FLAGS: [&str; 3] = ["--host", "--host-dir", "--no-local"];

pub(crate) fn remote_agents(command: &Command) -> &'static [RemoteAgent] {
    match command {
        Command::All(_) => &RemoteAgent::ALL,
        Command::Claude { .. } => &[RemoteAgent::Claude],
        Command::Agent(ccusage_cli::StandardAgent::Codex, ccusage_cli::AgentCommand::Report(_)) => {
            &[RemoteAgent::Codex]
        }
        Command::Agent(
            _,
            ccusage_cli::AgentCommand::Report(_) | ccusage_cli::AgentCommand::Statusline(_),
        )
        | Command::Statusline(_)
        | Command::Telemetry(_) => &[],
    }
}

pub(crate) fn validate(command: &Command, remote: &RemoteArgs) -> Result<(), String> {
    let agents = remote_agents(command);
    if agents.is_empty() {
        return Err(
            "--host, --host-dir and --no-local are supported only by daily, weekly, monthly and session reports of the unified, claude and codex commands, and by claude blocks"
                .to_string(),
        );
    }
    if remote.no_local && matches!(command, Command::All(_)) {
        return Err(
            "--no-local is supported only by `ccusage claude` and `ccusage codex` reports, because the unified report also reads other agents from this machine"
                .to_string(),
        );
    }
    if remote.no_local && remote.hosts.is_empty() {
        return Err("--no-local requires at least one --host".to_string());
    }
    if let Some(dir) = remote
        .host_dirs
        .iter()
        .find(|dir| !remote.hosts.contains(&dir.host))
    {
        return Err(format!(
            "--host-dir names host '{}', which is not selected with --host",
            dir.host
        ));
    }
    if let Some(dir) = remote
        .host_dirs
        .iter()
        .find(|dir| !agents.contains(&dir.agent))
    {
        return Err(format!(
            "--host-dir sets {} directories, which this report does not read",
            dir.agent.name()
        ));
    }
    Ok(())
}

pub(crate) fn sync(remote: &RemoteArgs, agents: &[RemoteAgent]) -> Result<RemoteRoots, String> {
    let cache = crate::http::ccusage_cache_dir()
        .map(|dir| dir.join("hosts"))
        .ok_or_else(|| {
            "Unable to resolve the cache directory for remote hosts: home directory is not set"
                .to_string()
        })?;
    create_private_dir(&cache)
        .map_err(|error| format!("Failed to create {}: {error}", cache.display()))?;
    let mut roots = RemoteRoots::default();
    for target in &remote.hosts {
        for warning in sync_host(&Rsync, &cache, target, remote, agents, &mut roots)? {
            warn(&warning);
        }
    }
    Ok(roots)
}

#[derive(Debug, Eq, PartialEq)]
struct Transfer {
    source: String,
    destination: PathBuf,
    filters: Vec<String>,
    links: Vec<String>,
}

#[derive(Debug, Default)]
struct Outcome {
    code: Option<i32>,
    skipped: Vec<String>,
}

trait Transport {
    fn run(&self, transfer: &Transfer) -> io::Result<Outcome>;
}

const SSH_CONNECTION_FAILED: i32 = 255;

struct Rsync;

impl Transport for Rsync {
    fn run(&self, transfer: &Transfer) -> io::Result<Outcome> {
        let mut process = Process::new("rsync");
        process.arg("-rtm");
        for filter in &transfer.filters {
            process.arg(format!("--filter={filter}"));
        }
        // NOTE(2026-12-02): rsync reads a destination such as `C:\\cache` as a remote host, so it is
        // passed as the working directory instead.
        let output = process
            .arg("--")
            .arg(&transfer.source)
            .arg(".")
            .current_dir(&transfer.destination)
            .stdin(Stdio::inherit())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .output()?;
        Ok(Outcome {
            code: output.status.code(),
            skipped: skipped_symlinks(&String::from_utf8_lossy(&output.stdout)),
        })
    }
}

// NOTE(2026-12-02): Without `-k`, openrsync and rsync 3 both report a skipped symlink with this
// line. `-k` would follow every directory symlink at any depth, so links are followed one
// fixed-layout directory at a time instead.
fn skipped_symlinks(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .filter_map(|line| {
            line.strip_prefix("skipping non-regular file \"")?
                .strip_suffix('"')
                .map(str::to_string)
        })
        .collect()
}

fn follow_link(transfer: &Transfer, name: &str) -> Transfer {
    let prefix = format!("/{name}/");
    let mut filters = Vec::new();
    for filter in &transfer.filters {
        match filter.split_once(' ') {
            Some((rule, pattern)) if pattern.starts_with(&prefix) => {
                filters.push(format!("{rule} {}", &pattern[prefix.len() - 1..]));
            }
            Some((_, pattern)) if pattern.starts_with('/') => {}
            _ => filters.push(filter.clone()),
        }
    }
    Transfer {
        source: format!("{}{name}/", transfer.source),
        destination: transfer.destination.join(name),
        filters,
        links: transfer
            .links
            .iter()
            .filter_map(|link| link.strip_prefix(&prefix[1..]).map(str::to_string))
            .collect(),
    }
}

struct Plan {
    transfers: Vec<(Transfer, Vec<(RemoteAgent, PathBuf)>)>,
}

fn plan_host(base: &Path, target: &str, remote: &RemoteArgs, agents: &[RemoteAgent]) -> Plan {
    let mut transfers = Vec::new();
    let default_agents = agents
        .iter()
        .copied()
        .filter(|agent| {
            !remote
                .host_dirs
                .iter()
                .any(|dir| dir.host == target && dir.agent == *agent)
        })
        .collect::<Vec<_>>();
    if !default_agents.is_empty() {
        let home = base.join("home");
        let mut filters = Vec::new();
        let mut links = Vec::new();
        let mut roots = Vec::new();
        for agent in default_agents {
            for (dir, store) in default_layout(agent) {
                push_subtree_filters(&mut filters, &mut links, dir, store);
            }
            roots.extend(
                default_roots(agent)
                    .iter()
                    .map(|root| (agent, home.join(root))),
            );
        }
        filters.push("- *".to_string());
        transfers.push((
            Transfer {
                source: format!("{target}:"),
                destination: home,
                filters,
                links,
            },
            roots,
        ));
    }
    for dir in remote
        .host_dirs
        .iter()
        .filter(|dir| dir.host == target && agents.contains(&dir.agent))
    {
        for path in &dir.paths {
            let root = base.join(dir.agent.name()).join(encode_path_segment(path));
            transfers.push((
                custom_transfer(target, dir.agent, path, &root),
                vec![(dir.agent, root)],
            ));
        }
    }
    Plan { transfers }
}

fn default_layout(agent: RemoteAgent) -> &'static [(&'static str, &'static [&'static str])] {
    match agent {
        RemoteAgent::Claude => &[
            (".claude", &["projects"]),
            (".config/claude", &["projects"]),
        ],
        RemoteAgent::Codex => &[(".codex", &["sessions", "archived_sessions"])],
    }
}

fn default_roots(agent: RemoteAgent) -> &'static [&'static str] {
    match agent {
        RemoteAgent::Claude => &[".claude", ".config/claude"],
        RemoteAgent::Codex => &[".codex"],
    }
}

fn usage_extensions(agent: RemoteAgent) -> &'static [&'static str] {
    match agent {
        RemoteAgent::Claude => &["jsonl"],
        RemoteAgent::Codex => &["jsonl", "jsonl.zst"],
    }
}

fn agent_for_subtree(subtree: &str) -> RemoteAgent {
    if subtree == "projects" {
        RemoteAgent::Claude
    } else {
        RemoteAgent::Codex
    }
}

// NOTE(2026-12-02): rsync does not descend into a directory excluded by the final `- *`, so every
// parent of a usage subtree is included explicitly and nothing else in the remote home is walked.
// Fixed-layout directories are included by name so that a symlink there is reported and followed.
fn push_subtree_filters(
    filters: &mut Vec<String>,
    links: &mut Vec<String>,
    dir: &str,
    subtrees: &[&str],
) {
    let mut parent = String::new();
    for component in dir.split('/') {
        parent.push('/');
        parent.push_str(component);
        let rule = format!("+ {parent}");
        if !filters.contains(&rule) {
            filters.push(rule);
            links.push(parent[1..].to_string());
        }
    }
    for subtree in subtrees {
        let prefix = format!("{parent}/{subtree}");
        filters.push(format!("+ {prefix}"));
        links.push(prefix[1..].to_string());
        filters.push(format!("+ {prefix}/**/"));
        for extension in usage_extensions(agent_for_subtree(subtree)) {
            filters.push(format!("+ {prefix}/**.{extension}"));
        }
    }
}

fn custom_transfer(target: &str, agent: RemoteAgent, path: &str, root: &Path) -> Transfer {
    let source = format!("{target}:{path}/");
    let mut filters = Vec::new();
    let mut links = Vec::new();
    let destination = match agent {
        RemoteAgent::Claude
            if Path::new(path)
                .file_name()
                .is_some_and(|name| name == "projects") =>
        {
            filters.push("+ */".to_string());
            filters.push("+ *.jsonl".to_string());
            root.join("projects")
        }
        RemoteAgent::Claude => {
            push_relative_subtree_filters(&mut filters, &mut links, &["projects"]);
            root.to_path_buf()
        }
        RemoteAgent::Codex => match Path::new(path).file_name().and_then(|name| name.to_str()) {
            Some(name @ ("sessions" | "archived_sessions")) => {
                filters.push("+ */".to_string());
                filters.push("+ *.jsonl".to_string());
                filters.push("+ *.jsonl.zst".to_string());
                root.join(name)
            }
            _ => {
                push_relative_subtree_filters(
                    &mut filters,
                    &mut links,
                    &["sessions", "archived_sessions"],
                );
                root.to_path_buf()
            }
        },
    };
    filters.push("- *".to_string());
    Transfer {
        source,
        destination,
        filters,
        links,
    }
}

fn push_relative_subtree_filters(
    filters: &mut Vec<String>,
    links: &mut Vec<String>,
    subtrees: &[&str],
) {
    for subtree in subtrees {
        filters.push(format!("+ /{subtree}"));
        links.push((*subtree).to_string());
        filters.push(format!("+ /{subtree}/**/"));
        for extension in usage_extensions(agent_for_subtree(subtree)) {
            filters.push(format!("+ /{subtree}/**.{extension}"));
        }
    }
}

fn encode_path_segment(path: &str) -> String {
    path.replace('%', "%25").replace('/', "%2F")
}

fn sync_host(
    transport: &dyn Transport,
    cache: &Path,
    target: &str,
    remote: &RemoteArgs,
    agents: &[RemoteAgent],
    roots: &mut RemoteRoots,
) -> Result<Vec<String>, String> {
    let mut warnings = Vec::new();
    let base = cache.join(host_cache_label(target));
    if let Err(message) = claim_host_dir(&base, target) {
        warnings.push(message);
        return Ok(warnings);
    }
    notice(&format!("Syncing usage logs from {target}..."));
    let plan = plan_host(&base, target, remote, agents);
    let mirrored = plan
        .transfers
        .iter()
        .flat_map(|(_, roots)| roots.iter().cloned())
        .collect::<Vec<_>>();
    let mut pending = plan
        .transfers
        .into_iter()
        .map(|(transfer, _)| transfer)
        .collect::<VecDeque<_>>();
    while let Some(transfer) = pending.pop_front() {
        let name = transfer
            .source
            .strip_suffix(':')
            .unwrap_or(&transfer.source);
        if let Err(error) = create_private_dir(&transfer.destination) {
            warnings.push(format!(
                "Failed to sync {name} (cannot create {}: {error}); using previously synced data where available",
                transfer.destination.display()
            ));
            continue;
        }
        let mut unreachable = false;
        let failure = match transport.run(&transfer) {
            Ok(outcome) => {
                for name in &outcome.skipped {
                    if transfer.links.contains(name) {
                        pending.push_back(follow_link(&transfer, name));
                    }
                }
                match outcome.code {
                    // NOTE(2026-12-02): Exit 24 means a source file vanished mid-transfer, as a
                    // rollout does when Codex compresses it.
                    Some(0 | 24) => None,
                    Some(SSH_CONNECTION_FAILED) => {
                        unreachable = true;
                        Some("ssh could not connect".to_string())
                    }
                    Some(code) => Some(format!("rsync exited with status {code}")),
                    None => Some("rsync was terminated by a signal".to_string()),
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err("Remote hosts require rsync on this machine and the remote host, but rsync was not found in PATH".to_string());
            }
            Err(error) => Some(format!("failed to run rsync: {error}")),
        };
        if let Some(failure) = failure {
            warnings.push(format!(
                "Failed to sync {name} ({failure}); using previously synced data where available"
            ));
        }
        if unreachable {
            break;
        }
    }
    for (agent, root) in mirrored {
        if root.is_dir() {
            if agent == RemoteAgent::Codex {
                warnings.extend(ccusage_adapter_codex::prune_superseded_rollouts(&root));
            }
            roots.push(agent, root);
        }
    }
    Ok(warnings)
}

// NOTE(2026-12-02): Distinct targets can share a cache label (`Me@Host` and `me-host`). The marker keeps one
// host's mirror from being read as another's.
fn claim_host_dir(base: &Path, target: &str) -> Result<(), String> {
    create_private_dir(base)
        .map_err(|error| format!("Failed to create {}: {error}", base.display()))?;
    let marker = base.join("target");
    match fs::read_to_string(&marker) {
        Ok(owner) if owner.trim_end() == target => Ok(()),
        Ok(owner) => Err(format!(
            "Skipping host {target}: its cache directory {} already holds data from {}; remove it to reuse the name",
            base.display(),
            owner.trim_end()
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => fs::write(&marker, target)
            .map_err(|error| format!("Failed to write {}: {error}", marker.display())),
        Err(error) => Err(format!("Failed to read {}: {error}", marker.display())),
    }
}

fn create_private_dir(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        builder.mode(0o700);
        builder.create(path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
    }
    #[cfg(not(unix))]
    builder.create(path)
}

fn notice(message: &str) {
    if ccusage_core::log_level() != Some(0) {
        ccusage_core::errln!("{message}");
    }
}

fn warn(message: &str) {
    if ccusage_core::log_level() != Some(0) {
        ccusage_core::errln!("WARN {message}");
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use ccusage_cli::HostDir;
    use ccusage_test_support::Fixture;

    use super::*;

    struct Recorded {
        transfers: RefCell<Vec<Transfer>>,
        exit: Option<i32>,
        symlinks: Vec<(&'static str, &'static str)>,
    }

    impl Recorded {
        fn exiting(exit: Option<i32>) -> Self {
            Self {
                transfers: RefCell::new(Vec::new()),
                exit,
                symlinks: Vec::new(),
            }
        }

        fn sources(&self) -> Vec<String> {
            self.transfers
                .borrow()
                .iter()
                .map(|transfer| transfer.source.clone())
                .collect()
        }
    }

    impl Transport for Recorded {
        fn run(&self, transfer: &Transfer) -> io::Result<Outcome> {
            self.transfers.borrow_mut().push(Transfer {
                source: transfer.source.clone(),
                destination: transfer.destination.clone(),
                filters: transfer.filters.clone(),
                links: transfer.links.clone(),
            });
            Ok(Outcome {
                code: self.exit,
                skipped: self
                    .symlinks
                    .iter()
                    .filter(|(source, _)| *source == transfer.source)
                    .map(|(_, name)| (*name).to_string())
                    .collect(),
            })
        }
    }

    fn remote(hosts: &[&str], dirs: &[&str]) -> RemoteArgs {
        RemoteArgs {
            hosts: hosts.iter().map(|host| (*host).to_string()).collect(),
            host_dirs: dirs
                .iter()
                .map(|dir| HostDir::parse(dir).unwrap())
                .collect(),
            ..RemoteArgs::default()
        }
    }

    #[test]
    fn default_transfer_includes_only_usage_log_subtrees_of_the_remote_home() {
        let plan = plan_host(
            Path::new("/cache/devbox"),
            "devbox",
            &remote(&["devbox"], &[]),
            &RemoteAgent::ALL,
        );
        let [(transfer, roots)] = plan.transfers.as_slice() else {
            panic!("expected one transfer");
        };
        assert_eq!(transfer.source, "devbox:");
        assert_eq!(transfer.destination, Path::new("/cache/devbox/home"));
        assert_eq!(
            transfer.filters,
            [
                "+ /.claude",
                "+ /.claude/projects",
                "+ /.claude/projects/**/",
                "+ /.claude/projects/**.jsonl",
                "+ /.config",
                "+ /.config/claude",
                "+ /.config/claude/projects",
                "+ /.config/claude/projects/**/",
                "+ /.config/claude/projects/**.jsonl",
                "+ /.codex",
                "+ /.codex/sessions",
                "+ /.codex/sessions/**/",
                "+ /.codex/sessions/**.jsonl",
                "+ /.codex/sessions/**.jsonl.zst",
                "+ /.codex/archived_sessions",
                "+ /.codex/archived_sessions/**/",
                "+ /.codex/archived_sessions/**.jsonl",
                "+ /.codex/archived_sessions/**.jsonl.zst",
                "- *",
            ]
        );
        assert_eq!(
            roots,
            &[
                (
                    RemoteAgent::Claude,
                    PathBuf::from("/cache/devbox/home/.claude")
                ),
                (
                    RemoteAgent::Claude,
                    PathBuf::from("/cache/devbox/home/.config/claude")
                ),
                (
                    RemoteAgent::Codex,
                    PathBuf::from("/cache/devbox/home/.codex")
                ),
            ]
        );
    }

    #[test]
    fn host_dir_replaces_the_default_directories_of_one_agent() {
        let plan = plan_host(
            Path::new("/cache/devbox"),
            "devbox",
            &remote(
                &["devbox"],
                &[
                    "devbox:claude=/data/claude,work/projects",
                    "other:codex=/srv/codex",
                ],
            ),
            &RemoteAgent::ALL,
        );
        let sources = plan
            .transfers
            .iter()
            .map(|(transfer, roots)| {
                (
                    transfer.source.as_str(),
                    transfer.destination.clone(),
                    roots.clone(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            sources,
            [
                (
                    "devbox:",
                    PathBuf::from("/cache/devbox/home"),
                    vec![(
                        RemoteAgent::Codex,
                        PathBuf::from("/cache/devbox/home/.codex")
                    )],
                ),
                (
                    "devbox:/data/claude/",
                    PathBuf::from("/cache/devbox/claude/%2Fdata%2Fclaude"),
                    vec![(
                        RemoteAgent::Claude,
                        PathBuf::from("/cache/devbox/claude/%2Fdata%2Fclaude")
                    )],
                ),
                (
                    "devbox:work/projects/",
                    PathBuf::from("/cache/devbox/claude/work%2Fprojects/projects"),
                    vec![(
                        RemoteAgent::Claude,
                        PathBuf::from("/cache/devbox/claude/work%2Fprojects")
                    )],
                ),
            ]
        );
        assert!(
            !plan.transfers[0]
                .0
                .filters
                .iter()
                .any(|filter| filter.contains("claude"))
        );
    }

    #[test]
    fn failed_sync_keeps_previously_mirrored_roots() {
        let fixture = Fixture::new();
        let cache = fixture.root().join("hosts");
        fixture.create_dir_all("hosts/devbox/home/.codex/sessions");
        let transport = Recorded::exiting(Some(255));
        let mut roots = RemoteRoots::default();
        sync_host(
            &transport,
            &cache,
            "devbox",
            &remote(&["devbox"], &[]),
            &RemoteAgent::ALL,
            &mut roots,
        )
        .unwrap();
        assert_eq!(transport.transfers.borrow().len(), 1);
        assert_eq!(roots.codex, [cache.join("devbox/home/.codex")]);
        assert!(roots.claude.is_empty());
    }

    #[test]
    fn a_cache_label_shared_by_another_target_is_not_reused() {
        let fixture = Fixture::new();
        let cache = fixture.root().join("hosts");
        fixture.create_dir_all("hosts/me-host/home/.codex/sessions");
        fixture.write_file("hosts/me-host/target", "me-host");
        let transport = Recorded::exiting(Some(0));
        let mut roots = RemoteRoots::default();
        sync_host(
            &transport,
            &cache,
            "me@host",
            &remote(&["me@host"], &[]),
            &RemoteAgent::ALL,
            &mut roots,
        )
        .unwrap();
        assert!(transport.transfers.borrow().is_empty());
        assert_eq!(roots, RemoteRoots::default());
    }

    #[test]
    fn vanished_source_files_do_not_fail_the_sync() {
        let fixture = Fixture::new();
        let transport = Recorded::exiting(Some(24));
        let warnings = sync_host(
            &transport,
            &fixture.root().join("hosts"),
            "devbox",
            &remote(&["devbox"], &[]),
            &RemoteAgent::ALL,
            &mut RemoteRoots::default(),
        )
        .unwrap();
        assert_eq!(warnings, Vec::<String>::new());
    }

    #[test]
    fn an_unreachable_host_skips_its_remaining_transfers() {
        let fixture = Fixture::new();
        let transport = Recorded::exiting(Some(255));
        let warnings = sync_host(
            &transport,
            &fixture.root().join("hosts"),
            "devbox",
            &remote(&["devbox"], &["devbox:codex=/srv/codex,/srv/old-codex"]),
            &RemoteAgent::ALL,
            &mut RemoteRoots::default(),
        )
        .unwrap();
        assert_eq!(transport.transfers.borrow().len(), 1);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
    }

    #[test]
    fn a_mirror_directory_that_cannot_be_created_skips_only_that_transfer() {
        let fixture = Fixture::new();
        fixture.write_file("hosts/devbox/home", "not a directory");
        let transport = Recorded::exiting(Some(0));
        let warnings = sync_host(
            &transport,
            &fixture.root().join("hosts"),
            "devbox",
            &remote(&["devbox"], &["devbox:codex=/srv/codex"]),
            &RemoteAgent::ALL,
            &mut RemoteRoots::default(),
        )
        .unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert_eq!(transport.sources(), ["devbox:/srv/codex/"]);
    }

    #[test]
    fn codex_host_dir_accepts_a_sessions_directory() {
        let plan = plan_host(
            Path::new("/cache/devbox"),
            "devbox",
            &remote(&["devbox"], &["devbox:codex=/srv/codex/sessions"]),
            &RemoteAgent::ALL,
        );
        let (transfer, roots) = plan.transfers.last().unwrap();
        let root = PathBuf::from("/cache/devbox/codex/%2Fsrv%2Fcodex%2Fsessions");
        assert_eq!(transfer.source, "devbox:/srv/codex/sessions/");
        assert_eq!(transfer.destination, root.join("sessions"));
        assert_eq!(
            transfer.filters,
            ["+ */", "+ *.jsonl", "+ *.jsonl.zst", "- *"]
        );
        assert_eq!(roots, &[(RemoteAgent::Codex, root)]);
    }

    #[test]
    fn skipped_symlinks_are_read_from_rsync_output() {
        assert_eq!(
            skipped_symlinks(
                "skipping non-regular file \".codex\"\nsent 10 bytes\nskipping non-regular file \".config/claude\"\n"
            ),
            [".codex", ".config/claude"]
        );
    }

    #[test]
    fn symlinked_layout_directories_are_followed_one_level_at_a_time() {
        let fixture = Fixture::new();
        let cache = fixture.root().join("hosts");
        let transport = Recorded {
            symlinks: vec![
                ("devbox:", ".config"),
                ("devbox:", ".claude/projects/evil"),
                ("devbox:.config/", "claude"),
                ("devbox:/srv/codex/", "sessions"),
                ("devbox:/srv/codex/sessions/", "2026"),
            ],
            ..Recorded::exiting(Some(0))
        };
        let warnings = sync_host(
            &transport,
            &cache,
            "devbox",
            &remote(&["devbox"], &["devbox:codex=/srv/codex"]),
            &RemoteAgent::ALL,
            &mut RemoteRoots::default(),
        )
        .unwrap();
        assert_eq!(warnings, Vec::<String>::new());
        assert_eq!(
            transport.sources(),
            [
                "devbox:",
                "devbox:/srv/codex/",
                "devbox:.config/",
                "devbox:/srv/codex/sessions/",
                "devbox:.config/claude/",
            ]
        );
        let transfers = transport.transfers.borrow();
        assert_eq!(transfers[2].destination, cache.join("devbox/home/.config"));
        assert_eq!(
            transfers[2].filters,
            [
                "+ /claude",
                "+ /claude/projects",
                "+ /claude/projects/**/",
                "+ /claude/projects/**.jsonl",
                "- *",
            ]
        );
        assert_eq!(transfers[2].links, ["claude", "claude/projects"]);
        assert_eq!(
            transfers[3].destination,
            cache.join("devbox/codex/%2Fsrv%2Fcodex/sessions")
        );
        assert_eq!(
            transfers[3].filters,
            ["+ /**/", "+ /**.jsonl", "+ /**.jsonl.zst", "- *",]
        );
        assert_eq!(
            transfers[4].filters,
            [
                "+ /projects",
                "+ /projects/**/",
                "+ /projects/**.jsonl",
                "- *"
            ]
        );
    }
}
