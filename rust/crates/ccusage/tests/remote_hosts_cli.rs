#![cfg(test)]
#![cfg(unix)]

use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use ccusage_test_support::Fixture;
use serde_json::Value;

mod support;

// The fake ssh runs the rsync server inside `<hosts>/<host>`, which stands in for that host's home.
const FAKE_SSH: &str = r#"#!/bin/sh
while [ "${1#-}" != "$1" ]; do shift; done
host=$1
shift
[ -d "$FAKE_HOSTS/$host" ] || { echo "ssh: connect to host $host: Connection refused" >&2; exit 255; }
cd "$FAKE_HOSTS/$host" && exec sh -c "$*"
"#;

fn claude_line(timestamp: &str, session: &str, id: &str, input: u64) -> String {
    format!(
        r#"{{"type":"assistant","timestamp":"{timestamp}","sessionId":"{session}","requestId":"req-{id}","message":{{"id":"msg-{id}","model":"claude-sonnet-4-20250514","usage":{{"input_tokens":{input},"output_tokens":10}}}}}}"#
    )
}

fn codex_rollout(timestamp: &str, id: &str, input: u64) -> String {
    format!(
        concat!(
            r#"{{"timestamp":"{ts}","type":"session_meta","payload":{{"id":"{id}"}}}}"#,
            "\n",
            r#"{{"timestamp":"{ts}","type":"turn_context","payload":{{"model":"gpt-5"}}}}"#,
            "\n",
            "{event}",
        ),
        ts = timestamp,
        id = id,
        event = codex_token_event(timestamp, input),
    )
}

fn codex_token_event(timestamp: &str, input: u64) -> String {
    format!(
        concat!(
            r#"{{"timestamp":"{ts}","type":"event_msg","payload":{{"type":"token_count","info":{{"last_token_usage":{{"input_tokens":{input},"cached_input_tokens":0,"output_tokens":10,"reasoning_output_tokens":0,"total_tokens":{total}}}}}}}}}"#,
            "\n"
        ),
        ts = timestamp,
        input = input,
        total = input + 10,
    )
}

const DEVBOX_ROLLOUT: &str = "hosts/devbox/.codex/sessions/2026/11/20/rollout-2026-11-20T12-00-00-22222222-2222-2222-2222-222222222222.jsonl";

fn set_mtime(path: &Path, seconds: u64) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds))
        .unwrap();
}

struct Hosts {
    fixture: Fixture,
}

impl Hosts {
    fn new() -> Self {
        let fixture = Fixture::new();
        fixture.write_file("fake-ssh", FAKE_SSH);
        std::fs::set_permissions(
            fixture.path("fake-ssh"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        fixture.write_file(
            "home/.claude/projects/-work-app/local.jsonl",
            [
                claude_line("2026-11-20T10:00:00Z", "local", "shared", 1000),
                claude_line("2026-11-20T11:00:00Z", "local", "local-only", 2000),
            ]
            .join("\n"),
        );
        fixture.write_file(
            "hosts/devbox/.claude/projects/-work-app/remote.jsonl",
            [
                claude_line("2026-11-20T10:00:00Z", "remote", "shared", 1000),
                claude_line("2026-11-21T09:00:00Z", "remote", "remote-only", 4000),
            ]
            .join("\n"),
        );
        fixture.write_file("hosts/devbox/.claude/.credentials.json", "{}");
        fixture.write_file("hosts/devbox/.claude/projects/-work-app/notes.txt", "x");
        fixture.write_file(
            DEVBOX_ROLLOUT,
            codex_rollout(
                "2026-11-20T12:00:00Z",
                "22222222-2222-2222-2222-222222222222",
                3000,
            ),
        );
        fixture.write_file("hosts/devbox/.codex/auth.json", "{}");
        fixture.write_file("hosts/devbox/.codex/history.jsonl", "{}");
        fixture.write_file(
            "hosts/build01/data/claude/projects/-srv-api/build.jsonl",
            claude_line("2026-11-22T09:00:00Z", "build", "build-only", 8000),
        );
        Self { fixture }
    }

    fn command(&self) -> Command {
        let mut command =
            support::hermetic_command_with_tools(self.fixture.root(), &["rsync", "sh"]);
        command
            .env("RSYNC_RSH", self.fixture.path("fake-ssh"))
            .env("FAKE_HOSTS", self.fixture.path("hosts"));
        command
    }

    fn cache(&self) -> PathBuf {
        self.fixture.path("xdg-cache/ccusage/hosts")
    }
}

fn run(command: &mut Command, args: &[&str]) -> Output {
    command.args(args).output().unwrap()
}

fn json_input_tokens(output: &Output) -> u64 {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    value["totals"]["inputTokens"].as_u64().unwrap()
}

fn files_under(root: &Path) -> Vec<String> {
    let mut files = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in ccusage_test_support::read_fixture_dir(&dir).unwrap() {
            let entry = entry.unwrap().path();
            if entry.is_dir() {
                pending.push(entry);
            } else {
                files.push(entry.strip_prefix(root).unwrap().display().to_string());
            }
        }
    }
    files.sort();
    files
}

#[test]
fn host_logs_merge_with_local_logs_and_dedupe_copied_requests() {
    let hosts = Hosts::new();
    let output = run(
        &mut hosts.command(),
        &["claude", "daily", "--json", "--offline", "--host", "devbox"],
    );
    assert_eq!(json_input_tokens(&output), 1000 + 2000 + 4000);
    assert!(String::from_utf8_lossy(&output.stderr).contains("Syncing usage logs from devbox"));
}

#[test]
fn no_local_reads_only_the_selected_hosts() {
    let hosts = Hosts::new();
    let output = run(
        &mut hosts.command(),
        &[
            "claude",
            "daily",
            "--json",
            "--offline",
            "--no-local",
            "--host",
            "devbox",
            "--host",
            "build01",
            "--host-dir",
            "build01:claude=data/claude",
        ],
    );
    assert_eq!(json_input_tokens(&output), 1000 + 4000 + 8000);
}

#[test]
fn codex_reports_and_the_unified_report_read_host_logs() {
    let hosts = Hosts::new();
    let codex = run(
        &mut hosts.command(),
        &["codex", "daily", "--json", "--offline", "--host", "devbox"],
    );
    assert_eq!(json_input_tokens(&codex), 3000);
    let unified = run(
        &mut hosts.command(),
        &["daily", "--json", "--offline", "--host", "devbox"],
    );
    assert_eq!(json_input_tokens(&unified), 1000 + 2000 + 4000 + 3000);
}

#[test]
fn only_usage_logs_are_copied_into_a_private_cache() {
    let hosts = Hosts::new();
    let output = run(
        &mut hosts.command(),
        &["daily", "--json", "--offline", "--host", "devbox"],
    );
    assert!(output.status.success());
    assert_eq!(
        files_under(&hosts.cache().join("devbox")),
        [
            "home/.claude/projects/-work-app/remote.jsonl",
            "home/.codex/sessions/2026/11/20/rollout-2026-11-20T12-00-00-22222222-2222-2222-2222-222222222222.jsonl",
            "target",
        ]
    );
    let mode = std::fs::metadata(hosts.cache())
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o700);
}

#[test]
fn unreachable_hosts_warn_and_keep_previously_synced_logs() {
    let hosts = Hosts::new();
    let synced = run(
        &mut hosts.command(),
        &["claude", "daily", "--json", "--offline", "--host", "devbox"],
    );
    assert!(synced.status.success());
    std::fs::rename(
        hosts.fixture.path("hosts/devbox"),
        hosts.fixture.path("gone"),
    )
    .unwrap();

    let output = run(
        &mut hosts.command(),
        &[
            "claude",
            "daily",
            "--json",
            "--offline",
            "--host",
            "devbox",
            "--host",
            "down",
        ],
    );
    assert_eq!(json_input_tokens(&output), 1000 + 2000 + 4000);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("WARN Failed to sync devbox ("), "{stderr}");
    assert!(stderr.contains("WARN Failed to sync down ("), "{stderr}");
}

#[test]
fn unsupported_commands_and_unsafe_hosts_are_usage_errors() {
    let hosts = Hosts::new();
    for args in [
        &["opencode", "daily", "--host", "devbox"][..],
        &["daily", "--no-local", "--host", "devbox"],
        &["claude", "daily", "--no-local"],
        &["claude", "daily", "--host=-oProxyCommand=touch"],
        &["claude", "daily", "--host-dir", "devbox:claude=/data"],
        &[
            "claude",
            "daily",
            "--host",
            "devbox",
            "--host-dir",
            "devbox:codex=/",
        ],
        &[
            "claude",
            "daily",
            "--host",
            "devbox",
            "--host-dir",
            "devbox:codex=-e",
        ],
        &[
            "claude",
            "daily",
            "--host",
            "devbox",
            "--host-dir",
            "devbox:claude=$(id)",
        ],
    ] {
        let output = run(&mut support::hermetic_command(hosts.fixture.root()), args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
    }
    assert!(!hosts.cache().exists());
}

#[test]
fn symlinked_remote_agent_directories_are_followed() {
    let hosts = Hosts::new();
    std::fs::rename(
        hosts.fixture.path("hosts/devbox/.codex"),
        hosts.fixture.path("hosts/devbox/dotfiles-codex"),
    )
    .unwrap();
    std::os::unix::fs::symlink("dotfiles-codex", hosts.fixture.path("hosts/devbox/.codex"))
        .unwrap();
    let output = run(
        &mut hosts.command(),
        &["codex", "daily", "--json", "--offline", "--host", "devbox"],
    );
    assert_eq!(json_input_tokens(&output), 3000);
}

fn codex_daily_input_tokens(hosts: &Hosts) -> u64 {
    json_input_tokens(&run(
        &mut hosts.command(),
        &["codex", "daily", "--json", "--offline", "--host", "devbox"],
    ))
}

/// Syncs the devbox rollout, then lets `replace` move its grown contents elsewhere on devbox.
fn sync_then_grow_rollout(hosts: &Hosts, replace: impl FnOnce(&Path, &str)) -> u64 {
    let rollout = hosts.fixture.path(DEVBOX_ROLLOUT);
    set_mtime(&rollout, 1_795_000_000);
    assert_eq!(codex_daily_input_tokens(hosts), 3000);
    let mut grown = std::fs::read_to_string(&rollout).unwrap();
    grown.push_str(&codex_token_event("2026-11-20T13:00:00Z", 1000));
    replace(&rollout, &grown);
    std::fs::remove_file(&rollout).unwrap();
    codex_daily_input_tokens(hosts)
}

#[test]
fn a_rollout_compressed_after_a_sync_replaces_the_stale_plain_copy() {
    let hosts = Hosts::new();
    let total = sync_then_grow_rollout(&hosts, |rollout, grown| {
        let compressed = rollout.with_extension("jsonl.zst");
        std::fs::write(
            &compressed,
            zstd::stream::encode_all(grown.as_bytes(), 3).unwrap(),
        )
        .unwrap();
        set_mtime(&compressed, 1_795_000_600);
    });
    assert_eq!(total, 3000 + 1000);
}

#[test]
fn a_compressed_rollout_that_kept_the_plain_mtime_still_replaces_the_stale_copy() {
    let hosts = Hosts::new();
    let total = sync_then_grow_rollout(&hosts, |rollout, grown| {
        let compressed = rollout.with_extension("jsonl.zst");
        std::fs::write(
            &compressed,
            zstd::stream::encode_all(grown.as_bytes(), 3).unwrap(),
        )
        .unwrap();
        set_mtime(&compressed, 1_795_000_000);
    });
    assert_eq!(total, 3000 + 1000);
}

#[test]
fn a_rollout_archived_after_a_sync_replaces_the_stale_session_copy() {
    let hosts = Hosts::new();
    let total = sync_then_grow_rollout(&hosts, |rollout, grown| {
        let archived = PathBuf::from(
            rollout
                .to_str()
                .unwrap()
                .replace("/.codex/sessions/", "/.codex/archived_sessions/"),
        );
        std::fs::create_dir_all(archived.parent().unwrap()).unwrap();
        std::fs::write(&archived, grown).unwrap();
    });
    assert_eq!(total, 3000 + 1000);
}

#[test]
fn a_single_agent_report_copies_only_that_agents_logs() {
    let codex = Hosts::new();
    assert_eq!(codex_daily_input_tokens(&codex), 3000);
    assert!(!codex.cache().join("devbox/home/.claude").exists());

    let claude = Hosts::new();
    let output = run(
        &mut claude.command(),
        &["claude", "daily", "--json", "--offline", "--host", "devbox"],
    );
    assert_eq!(json_input_tokens(&output), 1000 + 2000 + 4000);
    assert!(!claude.cache().join("devbox/home/.codex").exists());
}

#[test]
fn symlinks_inside_usage_directories_are_not_followed() {
    let hosts = Hosts::new();
    hosts.fixture.write_file(
        "hosts/devbox/elsewhere/other.jsonl",
        claude_line("2026-11-23T09:00:00Z", "other", "elsewhere", 16000),
    );
    std::os::unix::fs::symlink(
        "../../elsewhere",
        hosts.fixture.path("hosts/devbox/.claude/projects/evil"),
    )
    .unwrap();
    std::os::unix::fs::symlink(
        "..",
        hosts.fixture.path("hosts/devbox/.claude/projects/loop"),
    )
    .unwrap();
    let output = run(
        &mut hosts.command(),
        &["claude", "daily", "--json", "--offline", "--host", "devbox"],
    );
    assert_eq!(json_input_tokens(&output), 1000 + 2000 + 4000);
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("WARN"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        files_under(&hosts.cache().join("devbox/home/.claude")),
        ["projects/-work-app/remote.jsonl"]
    );
}

#[test]
fn symlinked_parents_of_default_directories_are_followed() {
    let hosts = Hosts::new();
    hosts.fixture.write_file(
        "hosts/devbox/dotfiles/config/claude/projects/-srv/config.jsonl",
        claude_line("2026-11-23T09:00:00Z", "config", "config-only", 16000),
    );
    std::os::unix::fs::symlink(
        "dotfiles/config",
        hosts.fixture.path("hosts/devbox/.config"),
    )
    .unwrap();
    std::fs::rename(
        hosts.fixture.path("hosts/devbox/.claude/projects"),
        hosts.fixture.path("hosts/devbox/dotfiles/projects"),
    )
    .unwrap();
    std::os::unix::fs::symlink(
        "../dotfiles/projects",
        hosts.fixture.path("hosts/devbox/.claude/projects"),
    )
    .unwrap();
    let output = run(
        &mut hosts.command(),
        &["claude", "daily", "--json", "--offline", "--host", "devbox"],
    );
    assert_eq!(json_input_tokens(&output), 1000 + 2000 + 4000 + 16000);
}
