//! `merkeb gitlab` and `merkeb bitbucket` — deploy on every push, through
//! the pipelines of the place the repository is kept at.
//!
//! As with `merkeb github`, the pipeline runs `merkeb deploy` itself: a
//! file in the repository says how, and an access token, kept as a
//! variable of the repository, lets it in.

use super::github_cmd::{
    INSTALLER, below, checkout, config_files_for, default_branch, git, out_of_reach, remove_token,
    token_name_for,
};
use crate::api::ApiClient;
use crate::{auth, output};
use anyhow::{Context, Result, bail};
use serde_yaml::Value;
use shared::{CreateToken, NewToken};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The variable of the repository that holds the access token.
const VARIABLE: &str = "MERKEB_TOKEN";
/// GitLab's pipeline, and the file of ours it is made to include.
const GITLAB_MAIN: &str = ".gitlab-ci.yml";
const GITLAB_JOB: &str = ".gitlab/merkeb.yml";
const GITLAB_NOTE: &str =
    "# The deploy to your merkeb server is in .gitlab/merkeb.yml, written by `merkeb gitlab`.";
/// Bitbucket's pipeline: the one file there is.
const BITBUCKET_FILE: &str = "bitbucket-pipelines.yml";
const BITBUCKET_NOTE: &str =
    "# Written by `merkeb bitbucket`. Deploys this project to your merkeb server on every push.";
/// Around the step in a file that may hold other people's steps too.
const BEGIN: &str = "# merkeb:begin";
const END: &str = "# merkeb:end";
const STEP_NAME: &str = "Deploy with merkeb";
/// What the deploy runs in: small, and with a package manager to get
/// `curl` from.
const IMAGE: &str = "debian:stable-slim";

// ── Text ───────────────────────────────────────────────────────────────────

/// A YAML scalar that says `text` and nothing else, whatever is in it.
fn single(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// The same for a shell.
fn shell(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn indent(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

/// Whether a line says something: it is not blank and not a comment.
fn meaningful(line: &str) -> bool {
    let line = line.trim();
    !line.is_empty() && !line.starts_with('#')
}

/// The key a line opens a block under, as in `main:`.
fn key_of(line: &str) -> Option<String> {
    let line = line.split(" #").next().unwrap_or(line).trim();
    let key = line.strip_suffix(':')?.trim();
    let key = key
        .strip_prefix('\'')
        .and_then(|key| key.strip_suffix('\''))
        .or_else(|| key.strip_prefix('"').and_then(|key| key.strip_suffix('"')))
        .unwrap_or(key);
    (!key.is_empty() && !key.starts_with("- ")).then(|| key.to_string())
}

/// Where the block that the line `start` opens ends: before the first
/// line that says something and is not deeper than `depth`, and before
/// the blank lines and comments in front of that.
fn block_end(lines: &[String], start: usize, depth: usize) -> usize {
    let mut end = (start + 1..lines.len())
        .find(|&at| meaningful(&lines[at]) && indent(&lines[at]) <= depth)
        .unwrap_or(lines.len());
    while end > start + 1 && !meaningful(&lines[end - 1]) {
        end -= 1;
    }
    end
}

fn lines_of(text: &str) -> Vec<String> {
    text.replace("\r\n", "\n")
        .lines()
        .map(str::to_string)
        .collect()
}

/// Lines as a file, with the line ends `like` has.
fn joined(lines: &[String], like: &str) -> String {
    let end = if like.contains("\r\n") { "\r\n" } else { "\n" };
    let mut text = lines.join(end);
    text.push_str(end);
    text
}

/// A branch that can be named in a pipeline's file without more care
/// than is taken here.
fn branch_ok(branch: &str) -> bool {
    !branch.is_empty()
        && branch
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '+' | '-'))
}

/// The host a remote address names and the path of the repository there.
fn remote_parts(remote: &str) -> Option<(String, String)> {
    let remote = remote.trim().trim_end_matches('/');
    let remote = remote.strip_suffix(".git").unwrap_or(remote);
    let (host, path) = if let Some((scheme, rest)) = remote.split_once("://") {
        let (authority, path) = rest.split_once('/')?;
        let host = authority.rsplit('@').next()?;
        // The port of an ssh address is not the one the pages are on.
        let host = if scheme == "ssh" {
            host.split(':').next()?
        } else {
            host
        };
        (host, path)
    } else {
        let (authority, path) = remote.split_once(':')?;
        (authority.rsplit('@').next()?, path)
    };
    let path = path.trim_matches('/');
    let whole = !host.is_empty()
        && host.contains('.')
        && path.split('/').count() >= 2
        && path
            .split('/')
            .all(|part| !part.is_empty() && !part.contains(['\\', ' ']));
    whole.then(|| (host.to_ascii_lowercase(), path.to_string()))
}

/// What the pipeline runs, one command to a line. A command of several
/// lines is one entry.
fn commands(dir: &str, server: &str, certificate: Option<&str>) -> Vec<String> {
    steps(
        dir,
        server,
        certificate,
        &[],
        &["merkeb deploy".to_string()],
    )
}

/// The commands of a job: merkeb installed and told where the server is,
/// `first` run where the job starts, and `run` in the project's directory.
fn steps(
    dir: &str,
    server: &str,
    certificate: Option<&str>,
    first: &[String],
    run: &[String],
) -> Vec<String> {
    let mut commands = vec![
        "apt-get update -qq && apt-get install -y -qq curl ca-certificates >/dev/null".to_string(),
        format!("curl -fsSL {INSTALLER} | MERKEB_INSTALL_DIR=/usr/local/bin sh"),
        format!("export MERKEB_SERVER={}", shell(server)),
    ];
    if let Some(certificate) = certificate {
        // The server's own certificate. merkeb talks to nothing that shows
        // another one. It is not a secret.
        let mut written = "cat > /tmp/merkeb-server.pem <<'MERKEB_CERTIFICATE'\n".to_string();
        for line in certificate.lines().filter(|line| !line.trim().is_empty()) {
            written.push_str(line.trim());
            written.push('\n');
        }
        written.push_str("MERKEB_CERTIFICATE");
        commands.push(written);
        commands.push("export MERKEB_CA_CERT=/tmp/merkeb-server.pem".to_string());
    }
    commands.extend(first.iter().cloned());
    if !dir.is_empty() {
        commands.push(format!("cd {}", shell(dir)));
    }
    commands.extend(run.iter().cloned());
    commands
}

/// Commands as the entries of a YAML list that begins `depth` deep.
fn listed(commands: &[String], depth: usize) -> Vec<String> {
    let pad = " ".repeat(depth);
    let mut lines = Vec::new();
    for command in commands {
        if command.contains('\n') {
            lines.push(format!("{pad}- |"));
            lines.extend(command.lines().map(|line| format!("{pad}  {line}")));
        } else {
            lines.push(format!("{pad}- {}", single(command)));
        }
    }
    lines
}

// ── GitLab ─────────────────────────────────────────────────────────────────

/// The stage the deploy is put in: `deploy`, which every pipeline has
/// unless its file names its stages and leaves that one out. Then it is
/// the last of those.
fn gitlab_stage(main: Option<&str>) -> String {
    let named: Vec<String> = main
        .and_then(|main| serde_yaml::from_str::<Value>(main).ok())
        .and_then(|main| main.get("stages").and_then(Value::as_sequence).cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|stage| stage.as_str().map(str::to_string))
        .collect();
    if named.is_empty() || named.iter().any(|stage| stage == "deploy") {
        return "deploy".to_string();
    }
    named
        .iter()
        .rev()
        .find(|stage| !matches!(stage.as_str(), ".pre" | ".post"))
        .cloned()
        .unwrap_or_else(|| "deploy".to_string())
}

/// The file with the job that deploys the project in `dir` on every push
/// to `branch`, and with `previews` the jobs for merge requests.
fn gitlab_job(
    branch: &str,
    stage: &str,
    dir: &str,
    server: &str,
    certificate: Option<&str>,
    previews: bool,
) -> String {
    let rule = format!(
        "$CI_COMMIT_BRANCH == \"{branch}\" && ($CI_PIPELINE_SOURCE == \"push\" || $CI_PIPELINE_SOURCE == \"web\")"
    );
    let mut lines = vec![
        "# Written by `merkeb gitlab`. Deploys this project to your merkeb server on".to_string(),
        format!("# every push to {branch}. Run `merkeb gitlab` again to write it anew, and"),
        "# `merkeb gitlab --remove` to stop.".to_string(),
        "merkeb-deploy:".to_string(),
        format!("  stage: {}", single(stage)),
        format!("  image: {IMAGE}"),
        "  rules:".to_string(),
        "    # Pushes to the branch, and pipelines started for it by hand.".to_string(),
        format!("    - if: {}", single(&rule)),
        "  # One deploy at a time: a second push waits for the first to finish.".to_string(),
        "  resource_group: merkeb-deploy".to_string(),
        "  script:".to_string(),
    ];
    lines.extend(listed(&commands(dir, server, certificate), 4));
    let mut text = lines.join("\n");
    text.push('\n');
    if previews {
        text.push_str(&gitlab_preview_jobs(stage, dir, server, certificate));
    }
    text
}

/// The rule of the jobs for merge requests: those from a branch of the
/// project itself. One from a copy of the project (a fork) is somebody
/// else's code, and is given neither the token nor a preview.
const GITLAB_MERGE_REQUEST: &str = "$CI_PIPELINE_SOURCE == \"merge_request_event\" && $CI_MERGE_REQUEST_SOURCE_PROJECT_ID == $CI_PROJECT_ID";
/// What a preview of a merge request is called.
const GITLAB_PREVIEW: &str = "mr-$CI_MERGE_REQUEST_IID";
const GITLAB_PREVIEW_JOB: &str = "merkeb-preview";
const GITLAB_PREVIEW_STOP: &str = "merkeb-preview-stop";
/// Where the job is told the address of the preview, for GitLab to show
/// on the merge request.
const GITLAB_PREVIEW_ENV: &str = "merkeb-preview.env";

/// Whether a job file that is there deploys previews.
fn gitlab_has_previews(job_file: &str) -> bool {
    job_file
        .lines()
        .any(|line| line == format!("{GITLAB_PREVIEW_JOB}:"))
}

/// The two jobs for merge requests: one deploys a preview of each, and
/// one deletes it, which GitLab runs when the merge request is merged or
/// closed.
fn gitlab_preview_jobs(stage: &str, dir: &str, server: &str, certificate: Option<&str>) -> String {
    let group = format!("merkeb-preview-{GITLAB_PREVIEW}");
    let environment = format!("merkeb-preview/{GITLAB_PREVIEW}");
    let head = |name: &str| {
        vec![
            format!("{name}:"),
            format!("  stage: {}", single(stage)),
            format!("  image: {IMAGE}"),
            "  rules:".to_string(),
        ]
    };
    let mut lines = vec![
        String::new(),
        "# Every merge request from a branch of this project is deployed as a preview".to_string(),
        "# of its own, with its address on the merge request, and deleted when the".to_string(),
        "# merge request is merged or closed. One from a fork is somebody else's".to_string(),
        "# code: it is not deployed.".to_string(),
    ];
    lines.extend(head(GITLAB_PREVIEW_JOB));
    lines.extend([
        format!("    - if: {}", single(GITLAB_MERGE_REQUEST)),
        "  # One at a time for a merge request: its last push is what is shown.".to_string(),
        format!("  resource_group: {}", single(&group)),
        "  environment:".to_string(),
        format!("    name: {}", single(&environment)),
        "    url: '$MERKEB_PREVIEW_URL'".to_string(),
        format!("    on_stop: {GITLAB_PREVIEW_STOP}"),
        "  artifacts:".to_string(),
        "    reports:".to_string(),
        format!("      dotenv: {GITLAB_PREVIEW_ENV}"),
        "  script:".to_string(),
    ]);
    let told = format!("\"$CI_PROJECT_DIR/{GITLAB_PREVIEW_ENV}\"");
    lines.extend(listed(
        &steps(
            dir,
            server,
            certificate,
            &[format!("export MERKEB_PREVIEW_ENV={told}")],
            &[
                format!("merkeb deploy --preview \"{GITLAB_PREVIEW}\""),
                // A preview without an address of its own: the merge
                // request is where to read about it.
                format!(
                    "[ -s {told} ] || echo \"MERKEB_PREVIEW_URL=$CI_MERGE_REQUEST_PROJECT_URL/-/merge_requests/$CI_MERGE_REQUEST_IID\" > {told}"
                ),
            ],
        ),
        4,
    ));
    lines.push(String::new());
    lines.extend(head(GITLAB_PREVIEW_STOP));
    lines.extend([
        format!("    - if: {}", single(GITLAB_MERGE_REQUEST)),
        "      # Run by GitLab when the merge request is merged or closed, or by hand.".to_string(),
        "      when: manual".to_string(),
        "      allow_failure: true".to_string(),
        format!("  resource_group: {}", single(&group)),
        "  environment:".to_string(),
        format!("    name: {}", single(&environment)),
        "    action: stop".to_string(),
        "  script:".to_string(),
    ]);
    lines.extend(listed(
        &steps(
            dir,
            server,
            certificate,
            &[],
            &[format!("merkeb preview delete \"{GITLAB_PREVIEW}\" --yes")],
        ),
        4,
    ));
    let mut text = lines.join("\n");
    text.push('\n');
    text
}

/// Whether the pipelines of a project are kept from running for merge
/// requests by the `workflow` of its own file.
fn gitlab_shuts_merge_requests_out(main: Option<&str>) -> bool {
    let Some(workflow) = main
        .and_then(|main| serde_yaml::from_str::<Value>(main).ok())
        .and_then(|main| main.get("workflow").cloned())
    else {
        return false;
    };
    let rules = serde_yaml::to_string(&workflow).unwrap_or_default();
    workflow.get("rules").is_some() && !rules.contains("merge_request")
}

fn include_line(pad: &str) -> String {
    format!("{pad}- local: {}", single(GITLAB_JOB))
}

/// Whether a file includes the job, and nothing was lost of what the
/// file was before.
fn gitlab_sound(before: Option<&str>, after: &str) -> bool {
    let Ok(now) = serde_yaml::from_str::<Value>(after) else {
        return false;
    };
    let included = now
        .get("include")
        .and_then(Value::as_sequence)
        .is_some_and(|all| {
            all.iter()
                .any(|one| one.get("local").and_then(Value::as_str) == Some(GITLAB_JOB))
        });
    if !included {
        return false;
    }
    match (before, without_include(after)) {
        (None, None) => true,
        (Some(before), Some(again)) => {
            let before = serde_yaml::from_str::<Value>(before);
            before.is_ok() && before.ok() == serde_yaml::from_str::<Value>(&again).ok()
        }
        _ => false,
    }
}

/// `.gitlab-ci.yml` with the job included. `None` when the file is
/// written in a way that cannot be added to without a risk to it.
fn with_include(existing: Option<&str>) -> Option<String> {
    let Some(existing) = existing.filter(|existing| existing.lines().any(meaningful)) else {
        let fresh = format!("{GITLAB_NOTE}\ninclude:\n{}\n", include_line("  "));
        return gitlab_sound(None, &fresh).then_some(fresh);
    };
    if existing.contains(GITLAB_JOB) {
        return Some(existing.to_string());
    }
    let mut lines = lines_of(existing);
    match lines.iter().position(|line| line.starts_with("include")) {
        None => {
            lines.push("include:".to_string());
            lines.push(include_line("  "));
        }
        Some(at) => {
            // Only a list, written one entry to a line, is added to.
            if lines[at].split(" #").next().unwrap_or_default().trim() != "include:" {
                return None;
            }
            let first = (at + 1..lines.len()).find(|&line| meaningful(&lines[line]))?;
            if !lines[first].trim_start().starts_with("- ") {
                return None;
            }
            let pad = " ".repeat(indent(&lines[first]));
            lines.insert(first, include_line(&pad));
        }
    }
    let text = joined(&lines, existing);
    gitlab_sound(Some(existing), &text).then_some(text)
}

/// `.gitlab-ci.yml` without the job. `None` when nothing is left of it.
fn without_include(existing: &str) -> Option<String> {
    let mut lines: Vec<String> = lines_of(existing)
        .into_iter()
        .filter(|line| {
            let ours = line.trim_start().starts_with("- ") && line.contains(GITLAB_JOB);
            !ours && line.trim() != GITLAB_NOTE
        })
        .collect();
    // An `include:` that includes nothing any more.
    if let Some(at) = lines
        .iter()
        .position(|line| line.split(" #").next().unwrap_or_default().trim_end() == "include:")
    {
        let next = (at + 1..lines.len()).find(|&line| meaningful(&lines[line]));
        if next.is_none_or(|next| indent(&lines[next]) == 0 && !lines[next].starts_with("- ")) {
            lines.remove(at);
        }
    }
    lines
        .iter()
        .any(|line| meaningful(line))
        .then(|| joined(&lines, existing))
}

/// The address of the project's pages.
fn gitlab_pages(host: &str, path: &str) -> String {
    format!("https://{host}/{path}")
}

fn glab(host: &str, args: &[&str]) -> Command {
    let mut command = Command::new("glab");
    command.args(args).env("GITLAB_HOST", host);
    command
}

/// Whether the GitLab CLI is there and logged in to `host`.
fn glab_ready(host: &str) -> bool {
    glab(host, &["auth", "status", "--hostname", host])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn glab_has_variable(host: &str, path: &str) -> bool {
    glab(host, &["variable", "get", VARIABLE, "--repo", path])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn glab_remove_variable(host: &str, path: &str) -> bool {
    glab(host, &["variable", "delete", VARIABLE, "--repo", path])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Store the token as a masked variable of the project with the GitLab
/// CLI. False when that is not installed, not logged in or not allowed to.
fn glab_store(host: &str, path: &str, token: &str) -> bool {
    if !glab_ready(host) {
        return false;
    }
    // One of an earlier run cannot be set a second time.
    glab_remove_variable(host, path);
    let Ok(mut child) = glab(
        host,
        &[
            "variable", "set", VARIABLE, "--masked", "--raw", "--repo", path,
        ],
    )
    .stdin(Stdio::piped())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .spawn() else {
        return false;
    };
    let written = child
        .stdin
        .take()
        .is_some_and(|mut stdin| stdin.write_all(token.as_bytes()).is_ok());
    child.wait().is_ok_and(|status| status.success()) && written && glab_has_variable(host, path)
}

// ── Bitbucket ──────────────────────────────────────────────────────────────

/// The step that deploys, as the entry of a list that begins `depth` deep.
fn bitbucket_step(depth: usize, dir: &str, server: &str, certificate: Option<&str>) -> Vec<String> {
    let pad = " ".repeat(depth);
    let mut lines = vec![
        format!("{pad}{BEGIN} (written by `merkeb bitbucket`: run it again to write this anew)"),
        format!("{pad}- step:"),
        format!("{pad}    name: {STEP_NAME}"),
        format!("{pad}    image: {IMAGE}"),
        format!("{pad}    script:"),
    ];
    lines.extend(listed(&commands(dir, server, certificate), depth + 6));
    lines.push(format!("{pad}{END}"));
    lines
}

/// What is left of a pipeline's file without the step.
#[derive(Debug, PartialEq)]
enum Without {
    /// It had no step of ours.
    Same,
    Changed(String),
    /// Nothing that says anything.
    Nothing,
}

fn bitbucket_without(existing: &str) -> Without {
    let mut lines = lines_of(existing);
    let begin = lines
        .iter()
        .position(|line| line.trim_start().starts_with(BEGIN));
    let end = lines.iter().position(|line| line.trim() == END);
    let (Some(begin), Some(end)) = (begin, end) else {
        return Without::Same;
    };
    if end < begin {
        return Without::Same;
    }
    lines.drain(begin..=end);
    // What was there only to hold the step goes with it.
    let mut at = begin;
    while let Some(before) = (0..at).rev().find(|&line| meaningful(&lines[line])) {
        let after = (at..lines.len()).find(|&line| meaningful(&lines[line]));
        let empty = key_of(&lines[before]).is_some()
            && after.is_none_or(|after| indent(&lines[after]) <= indent(&lines[before]));
        if !empty {
            break;
        }
        lines.remove(before);
        at = before;
    }
    lines.retain(|line| line.trim() != BITBUCKET_NOTE);
    if lines.iter().any(|line| meaningful(line)) {
        Without::Changed(joined(&lines, existing))
    } else {
        Without::Nothing
    }
}

/// Whether the step is the last of what runs for `branch`, once, and the
/// file without it is what it was before.
fn bitbucket_sound(before: Option<&str>, after: &str, branch: &str) -> bool {
    let Ok(now) = serde_yaml::from_str::<Value>(after) else {
        return false;
    };
    let ours = |step: &Value| {
        step.get("step")
            .and_then(|step| step.get("name"))
            .and_then(Value::as_str)
            == Some(STEP_NAME)
    };
    let placed = now
        .get("pipelines")
        .and_then(|pipelines| pipelines.get("branches"))
        .and_then(|branches| branches.get(branch))
        .and_then(Value::as_sequence)
        .is_some_and(|steps| {
            steps.iter().filter(|step| ours(step)).count() == 1 && steps.last().is_some_and(ours)
        });
    if !placed {
        return false;
    }
    match (before, bitbucket_without(after)) {
        (None, Without::Nothing) => true,
        (Some(before), Without::Changed(again)) => {
            let before = serde_yaml::from_str::<Value>(before);
            before.is_ok() && before.ok() == serde_yaml::from_str::<Value>(&again).ok()
        }
        _ => false,
    }
}

/// `bitbucket-pipelines.yml` with the step as the last of what runs on a
/// push to `branch`. `None` when the file is written in a way that cannot
/// be added to without changing what else runs: then it is left alone.
fn bitbucket_with(
    existing: Option<&str>,
    branch: &str,
    step: &dyn Fn(usize) -> Vec<String>,
) -> Option<String> {
    // Without the step of an earlier run, which may be for another branch.
    let stripped = match existing.map(bitbucket_without) {
        Some(Without::Changed(text)) => Some(text),
        Some(Without::Nothing) | None => None,
        Some(Without::Same) => existing
            .filter(|existing| existing.lines().any(meaningful))
            .map(str::to_string),
    };
    let entry = |depth: usize| {
        let mut lines = vec![format!("{}{}:", " ".repeat(depth), single(branch))];
        lines.extend(step(depth + 2));
        lines
    };
    let Some(before) = stripped.as_deref() else {
        let mut lines = vec![
            BITBUCKET_NOTE.to_string(),
            "pipelines:".to_string(),
            "  branches:".to_string(),
        ];
        lines.extend(entry(4));
        let text = joined(&lines, existing.unwrap_or_default());
        return bitbucket_sound(None, &text, branch).then_some(text);
    };
    let mut lines = lines_of(before);
    if lines
        .iter()
        .any(|line| line[..line.len() - line.trim_start().len()].contains('\t'))
    {
        return None;
    }

    let placed = (|| {
        let Some(pipelines) = lines
            .iter()
            .position(|line| indent(line) == 0 && key_of(line).as_deref() == Some("pipelines"))
        else {
            if lines.iter().any(|line| line.starts_with("pipelines")) {
                return None;
            }
            let mut added = vec!["pipelines:".to_string(), "  branches:".to_string()];
            added.extend(entry(4));
            return Some((lines.len(), added));
        };
        let end = block_end(&lines, pipelines, 0);
        let first = (pipelines + 1..end).find(|&at| meaningful(&lines[at]))?;
        let depth = indent(&lines[first]);
        if depth == 0 {
            return None;
        }
        let kinds: Vec<usize> = (pipelines + 1..end)
            .filter(|&at| meaningful(&lines[at]) && indent(&lines[at]) == depth)
            .collect();
        // What runs for a branch that nothing else names.
        let has_default = kinds
            .iter()
            .any(|&at| lines[at].trim_start().starts_with("default"));
        let Some(branches) = kinds
            .iter()
            .copied()
            .find(|&at| key_of(&lines[at]).as_deref() == Some("branches"))
        else {
            // Naming the branch would take it away from `default`.
            if has_default
                || kinds
                    .iter()
                    .any(|&at| lines[at].trim_start().starts_with("branches"))
            {
                return None;
            }
            let mut added = vec![format!("{}branches:", " ".repeat(depth))];
            added.extend(entry(depth * 2));
            return Some((end, added));
        };
        let branches_end = block_end(&lines, branches, depth);
        let first = (branches + 1..branches_end).find(|&at| meaningful(&lines[at]))?;
        let below = indent(&lines[first]);
        if below <= depth {
            return None;
        }
        let names: Vec<usize> = (branches + 1..branches_end)
            .filter(|&at| meaningful(&lines[at]) && indent(&lines[at]) == below)
            .collect();
        let mut keys = Vec::new();
        for &at in &names {
            keys.push((at, key_of(&lines[at])?));
        }
        match keys.iter().find(|(_, key)| key == branch) {
            Some(&(at, _)) => {
                let end = block_end(&lines, at, below);
                let first = (at + 1..end).find(|&line| meaningful(&lines[line]))?;
                let steps = indent(&lines[first]);
                if steps <= below || !lines[first].trim_start().starts_with("- ") {
                    return None;
                }
                Some((end, step(steps)))
            }
            None => {
                // A pattern may be what runs for the branch now, and so may
                // `default`: an entry of its own would take it from them.
                if has_default
                    || keys
                        .iter()
                        .any(|(_, key)| key.contains(['*', '?', '{', '[']))
                {
                    return None;
                }
                Some((branches_end, entry(below)))
            }
        }
    })();
    let (at, added) = placed?;
    lines.splice(at..at, added);
    let text = joined(&lines, before);
    bitbucket_sound(Some(before), &text, branch).then_some(text)
}

// ── The commands ───────────────────────────────────────────────────────────

/// What both commands find out before they change anything.
struct Ready {
    root: PathBuf,
    dir: String,
    host: String,
    path: String,
    /// Files that have to be in the repository for a deploy to work.
    files: Vec<String>,
}

fn ready(here: &Path, command: &str, forge: &str, deployed: bool) -> Result<Ready> {
    let (root, dir, remote) = checkout(here, command, forge)?;
    let (host, path) = remote_parts(&remote).with_context(|| {
        format!("The remote 'origin' ({remote}) is not the address of a repository at {forge}.")
    })?;
    if host == "github.com" {
        bail!(
            "The remote 'origin' ({remote}) is a GitHub repository. For that there is `merkeb github`."
        );
    }
    if command == "bitbucket" && host != "bitbucket.org" {
        bail!(
            "The remote 'origin' ({remote}) is not a repository at bitbucket.org, where Bitbucket's pipelines run."
        );
    }
    if command == "gitlab" && host == "bitbucket.org" {
        bail!(
            "The remote 'origin' ({remote}) is a Bitbucket repository. For that there is `merkeb bitbucket`."
        );
    }
    let mut files = Vec::new();
    if deployed {
        for file in config_files_for(here, command)? {
            let name = below(&root, &file);
            if git(&root, &["check-ignore", "-q", "--", &name]).is_some() {
                bail!(
                    "{name} is ignored by git, so {forge} would not have it and could not tell which app to deploy. Take it out of .gitignore."
                );
            }
            let committed = git(&root, &["ls-files", "--error-unmatch", "--", &name]).is_some()
                && git(&root, &["status", "--porcelain", "--", &name])
                    .is_some_and(|changes| changes.is_empty());
            if !committed {
                files.push(name);
            }
        }
    }
    Ok(Ready {
        root,
        dir,
        host,
        path,
        files,
    })
}

/// The login a pipeline can use, and the server as it is reached with it.
fn login(forge: &str) -> Result<(ApiClient, Option<String>)> {
    let login = auth::require_login()?;
    if login.accept_invalid_certs == Some(true) {
        bail!(
            "This login accepts any certificate (`--insecure`), which a pipeline should not. Log in again without it, with `--ca-cert` when the server has its own certificate."
        );
    }
    let client = ApiClient::with_credentials(&login)?;
    if out_of_reach(client.server()) {
        output::warn(&format!(
            "{} is an address only this computer or its network reaches. {forge}'s machines have to reach the server to deploy to it.",
            client.server()
        ));
    }
    Ok((client, login.ca_cert))
}

fn branch_named(branch: Option<String>, here: &Path) -> Result<String> {
    let branch = branch.unwrap_or_else(|| default_branch(here));
    if !branch_ok(&branch) {
        bail!(
            "'{branch}' cannot be written into a pipeline as it is: only letters, digits, '.', '_', '/', '+' and '-' are taken in the name of the branch."
        );
    }
    Ok(branch)
}

/// A token of that name is from an earlier run. Its value cannot be read
/// back, so it is replaced.
async fn new_token(client: &ApiClient, name: &str) -> Result<String> {
    remove_token(client, name).await?;
    let created: NewToken = client
        .post(
            "/auth/tokens",
            &CreateToken {
                name: name.to_string(),
            },
        )
        .await?;
    Ok(created.token)
}

fn write(root: &Path, name: &str, text: &str) -> Result<()> {
    let path = root.join(name);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create {}", parent.display()))?;
    }
    std::fs::write(&path, text).with_context(|| format!("Failed to write {}", path.display()))
}

fn show_token(name: &str, token: &str) {
    output::success(&format!("Created the access token '{name}':"));
    println!();
    println!("  {token}");
    println!();
}

fn say_to_commit(branch: &str, files: &[String]) {
    println!();
    output::info(&format!(
        "Every push to '{branch}' deploys once this is committed and pushed:"
    ));
    for name in files {
        output::hint(&format!("  {name}"));
    }
}

/// `merkeb gitlab [--branch name]`
pub async fn gitlab(branch: Option<String>, previews: bool) -> Result<()> {
    let here = std::env::current_dir()?;
    let ready = ready(&here, "gitlab", "GitLab", true)?;
    let (client, certificate) = login("GitLab")?;
    let branch = branch_named(branch, &here)?;

    let main_path = ready.root.join(GITLAB_MAIN);
    let main = std::fs::read_to_string(&main_path).ok();
    let stage = gitlab_stage(main.as_deref());
    // Previews that are there are kept up to date with the server and the place.
    let previews = previews
        || std::fs::read_to_string(ready.root.join(GITLAB_JOB))
            .is_ok_and(|job| gitlab_has_previews(&job));
    write(
        &ready.root,
        GITLAB_JOB,
        &gitlab_job(
            &branch,
            &stage,
            &ready.dir,
            client.server(),
            certificate.as_deref(),
            previews,
        ),
    )?;
    output::success(&format!("Wrote {GITLAB_JOB}"));
    let mut to_commit = vec![GITLAB_JOB.to_string()];
    let mut by_hand = false;
    match with_include(main.as_deref()) {
        Some(text) if Some(&text) == main.as_ref() => {}
        Some(text) => {
            write(&ready.root, GITLAB_MAIN, &text)?;
            output::success(&if main.is_some() {
                format!("Added it to what {GITLAB_MAIN} includes")
            } else {
                format!("Wrote {GITLAB_MAIN}, which includes it")
            });
            to_commit.push(GITLAB_MAIN.to_string());
        }
        None => by_hand = true,
    }
    if by_hand {
        output::warn(&format!(
            "{GITLAB_MAIN} was left as it is: its `include` is written in a way that is not added to here. Add this entry to it yourself:"
        ));
        output::hint(&format!("  {}", include_line("").trim_start()));
    }

    let name = token_name_for("gitlab", &ready.path);
    let token = new_token(&client, &name).await?;
    let pages = gitlab_pages(&ready.host, &ready.path);
    if glab_store(&ready.host, &ready.path, &token) {
        output::success(&format!(
            "Created the access token '{name}' and stored it as the masked variable {VARIABLE} of {}",
            ready.path
        ));
    } else {
        show_token(&name, &token);
        output::warn(&format!(
            "It is shown this once, and could not be stored for you (that takes the GitLab CLI, `glab`, logged in). Add it as a CI/CD variable named {VARIABLE}, masked, and {}:",
            match previews {
                true => "not protected, since merge requests are not".to_string(),
                false => format!("not protected unless '{branch}' is a protected branch"),
            }
        ));
        output::hint(&format!("  {pages}/-/settings/ci_cd"));
    }

    to_commit.extend(ready.files.iter().cloned());
    say_to_commit(&branch, &to_commit);
    if previews {
        output::info(
            "And every merge request from a branch of this project is deployed as a preview of its own, with its address on the merge request, until it is merged or closed.",
        );
        output::hint(
            "A preview has the app's secrets as they are when it is made, databases of its own that start empty, and no scheduled jobs.",
        );
        if gitlab_shuts_merge_requests_out(main.as_deref()) {
            output::warn(&format!(
                "The `workflow` rules of {GITLAB_MAIN} let no pipeline run for merge requests, so no preview would be made. Add a rule to them: - if: '$CI_PIPELINE_SOURCE == \"merge_request_event\"'"
            ));
        }
    }
    output::hint(&format!(
        "Each deploy and its output is on {pages}/-/pipelines"
    ));
    Ok(())
}

/// `merkeb gitlab --remove`
pub async fn gitlab_remove() -> Result<()> {
    let here = std::env::current_dir()?;
    let ready = ready(&here, "gitlab", "GitLab", false)?;
    let mut changed = Vec::new();

    let job = ready.root.join(GITLAB_JOB);
    if job.exists() {
        std::fs::remove_file(&job)
            .with_context(|| format!("Failed to remove {}", job.display()))?;
        // The directory, when the job was all it held.
        if let Some(parent) = job.parent() {
            let _ = std::fs::remove_dir(parent);
        }
        output::success(&format!("Removed {GITLAB_JOB}"));
        changed.push(GITLAB_JOB);
    }
    let main_path = ready.root.join(GITLAB_MAIN);
    if let Ok(main) = std::fs::read_to_string(&main_path)
        && main.contains(GITLAB_JOB)
    {
        match without_include(&main) {
            Some(text) => {
                write(&ready.root, GITLAB_MAIN, &text)?;
                output::success(&format!("Took it out of what {GITLAB_MAIN} includes"));
            }
            None => {
                std::fs::remove_file(&main_path)
                    .with_context(|| format!("Failed to remove {}", main_path.display()))?;
                output::success(&format!("Removed {GITLAB_MAIN}, which held nothing else"));
            }
        }
        changed.push(GITLAB_MAIN);
    }

    let client = ApiClient::from_login()?;
    let name = token_name_for("gitlab", &ready.path);
    let had_token = remove_token(&client, &name).await?;
    if had_token {
        output::success(&format!(
            "Removed the access token '{name}'. GitLab can no longer deploy."
        ));
    }
    let known = glab_ready(&ready.host);
    let had_variable = known && glab_has_variable(&ready.host, &ready.path);
    if had_variable && glab_remove_variable(&ready.host, &ready.path) {
        output::success(&format!(
            "Removed the variable {VARIABLE} of {}",
            ready.path
        ));
    } else if !known || had_variable {
        output::hint(&format!(
            "The variable {VARIABLE} of {} was not removed (that takes the GitLab CLI, `glab`, logged in). It opens nothing any more.",
            ready.path
        ));
    }
    if changed.is_empty() && !had_token && known && !had_variable {
        output::info(
            "Pushes to this repository were not being deployed: there was nothing to remove.",
        );
    }
    if !changed.is_empty() {
        output::info(&format!(
            "Commit and push the change to {} to stop it on GitLab.",
            changed.join(" and ")
        ));
    }
    Ok(())
}

/// `merkeb bitbucket [--branch name]`
pub async fn bitbucket(branch: Option<String>) -> Result<()> {
    let here = std::env::current_dir()?;
    let ready = ready(&here, "bitbucket", "Bitbucket", true)?;
    let (client, certificate) = login("Bitbucket")?;
    let branch = branch_named(branch, &here)?;

    let path = ready.root.join(BITBUCKET_FILE);
    let existing = std::fs::read_to_string(&path).ok();
    let server = client.server().to_string();
    let step = |depth: usize| bitbucket_step(depth, &ready.dir, &server, certificate.as_deref());
    let mut to_commit = Vec::new();
    match bitbucket_with(existing.as_deref(), &branch, &step) {
        Some(text) => {
            write(&ready.root, BITBUCKET_FILE, &text)?;
            output::success(&if existing.is_some() {
                format!("Added the deploy to what {BITBUCKET_FILE} runs on a push to '{branch}'")
            } else {
                format!("Wrote {BITBUCKET_FILE}")
            });
            to_commit.push(BITBUCKET_FILE.to_string());
        }
        None => {
            output::warn(&format!(
                "{BITBUCKET_FILE} was left as it is: the step could not be added without changing what else runs for '{branch}' (a `default` or a pattern runs for it now, or the file is written in a way that is not added to here). Add this as the last step of what runs on a push to '{branch}':"
            ));
            println!();
            for line in step(0)
                .iter()
                .filter(|line| !line.starts_with(BEGIN) && !line.starts_with(END))
            {
                println!("  {line}");
            }
            println!();
        }
    }

    let name = token_name_for("bitbucket", &ready.path);
    let token = new_token(&client, &name).await?;
    show_token(&name, &token);
    output::warn(&format!(
        "It is shown this once. Add it as a repository variable named {VARIABLE}, with Secured ticked: Repository settings, then Pipelines, then Repository variables. Pipelines has to be switched on there too (Pipelines, then Settings)."
    ));
    output::hint(&format!("  https://bitbucket.org/{}/admin", ready.path));

    to_commit.extend(ready.files.iter().cloned());
    if !to_commit.is_empty() {
        say_to_commit(&branch, &to_commit);
    }
    output::hint(&format!(
        "Each deploy and its output is on https://bitbucket.org/{}/pipelines",
        ready.path
    ));
    Ok(())
}

/// `merkeb bitbucket --remove`
pub async fn bitbucket_remove() -> Result<()> {
    let here = std::env::current_dir()?;
    let ready = ready(&here, "bitbucket", "Bitbucket", false)?;
    let path = ready.root.join(BITBUCKET_FILE);
    let mut changed = false;
    if let Ok(existing) = std::fs::read_to_string(&path) {
        match bitbucket_without(&existing) {
            Without::Same => {}
            Without::Changed(text) => {
                write(&ready.root, BITBUCKET_FILE, &text)?;
                output::success(&format!("Took the deploy out of {BITBUCKET_FILE}"));
                changed = true;
            }
            Without::Nothing => {
                std::fs::remove_file(&path)
                    .with_context(|| format!("Failed to remove {}", path.display()))?;
                output::success(&format!(
                    "Removed {BITBUCKET_FILE}, which held nothing else"
                ));
                changed = true;
            }
        }
    }
    let client = ApiClient::from_login()?;
    let name = token_name_for("bitbucket", &ready.path);
    let had_token = remove_token(&client, &name).await?;
    if had_token {
        output::success(&format!(
            "Removed the access token '{name}'. Bitbucket can no longer deploy."
        ));
        output::hint(&format!(
            "The repository variable {VARIABLE} opens nothing any more. Delete it under Repository settings, then Pipelines, then Repository variables."
        ));
    }
    if !changed && !had_token {
        output::info(
            "Pushes to this repository were not being deployed: there was nothing to remove.",
        );
    }
    if changed {
        output::info(&format!(
            "Commit and push the change to {BITBUCKET_FILE} to stop it on Bitbucket."
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CERT: &str = "-----BEGIN CERTIFICATE-----\nAAAA\nBBBB\n-----END CERTIFICATE-----\n";

    fn yaml(text: &str) -> Value {
        serde_yaml::from_str(text).unwrap_or_else(|e| panic!("not YAML ({e}):\n{text}"))
    }

    fn step(depth: usize) -> Vec<String> {
        bitbucket_step(depth, "apps/shop", "https://203.0.113.10:8443", Some(CERT))
    }

    /// The commands of a parsed `script`, as a shell would be given them.
    fn script(list: &Value) -> Vec<String> {
        list.as_sequence()
            .expect("a list of commands")
            .iter()
            .map(|line| line.as_str().expect("a command").to_string())
            .collect()
    }

    #[test]
    fn a_repository_is_read_from_every_form_of_address() {
        for (remote, host, path) in [
            ("https://gitlab.com/ada/shop.git", "gitlab.com", "ada/shop"),
            (
                "https://gitlab.com/ada/team/shop",
                "gitlab.com",
                "ada/team/shop",
            ),
            (
                "git@gitlab.com:ada/team/shop.git",
                "gitlab.com",
                "ada/team/shop",
            ),
            (
                "https://oauth2:secret@git.example.com:8443/ada/shop.git/",
                "git.example.com:8443",
                "ada/shop",
            ),
            (
                "ssh://git@git.example.com:2222/ada/shop.git",
                "git.example.com",
                "ada/shop",
            ),
            (
                "git@bitbucket.org:Ada/shop.git",
                "bitbucket.org",
                "Ada/shop",
            ),
            (
                "https://ada@bitbucket.org/ada/shop.git",
                "bitbucket.org",
                "ada/shop",
            ),
        ] {
            assert_eq!(
                remote_parts(remote),
                Some((host.to_string(), path.to_string())),
                "{remote}"
            );
        }
        for remote in [
            "https://gitlab.com/ada",
            "C:\\code\\shop",
            "/srv/git/shop.git",
            "shop",
        ] {
            assert_eq!(remote_parts(remote), None, "{remote}");
        }
    }

    #[test]
    fn branches_that_need_more_care_are_not_taken() {
        for good in ["main", "release/1.2", "feature_x-1+2"] {
            assert!(branch_ok(good), "{good}");
        }
        for bad in ["", "a b", "it's", "say\"so", "x*", "{a}", "$HOME"] {
            assert!(!branch_ok(bad), "{bad}");
        }
    }

    #[test]
    fn the_commands_install_merkeb_and_deploy_from_where_the_project_is() {
        let all = commands("apps/it's", "https://203.0.113.10:8443", Some(CERT));
        assert!(all[0].starts_with("apt-get update"));
        assert!(all[1].contains("install.sh | MERKEB_INSTALL_DIR=/usr/local/bin sh"));
        assert_eq!(all[2], "export MERKEB_SERVER='https://203.0.113.10:8443'");
        assert_eq!(
            all[3],
            "cat > /tmp/merkeb-server.pem <<'MERKEB_CERTIFICATE'\n-----BEGIN CERTIFICATE-----\nAAAA\nBBBB\n-----END CERTIFICATE-----\nMERKEB_CERTIFICATE"
        );
        assert_eq!(all[4], "export MERKEB_CA_CERT=/tmp/merkeb-server.pem");
        assert_eq!(all[5], "cd 'apps/it'\\''s'");
        assert_eq!(all[6], "merkeb deploy");
        // In the root, with a certificate anyone trusts: none of that.
        let plain = commands("", "https://merkeb.example.com", None);
        assert_eq!(plain.len(), 4);
        assert_eq!(plain[3], "merkeb deploy");
    }

    #[test]
    fn the_gitlab_job_says_in_yaml_what_was_meant() {
        let text = gitlab_job(
            "release/1",
            "deploy",
            "apps/shop",
            "https://203.0.113.10:8443",
            Some(CERT),
            false,
        );
        assert!(!gitlab_has_previews(&text));
        assert_eq!(yaml(&text).as_mapping().unwrap().len(), 1);
        let job = &yaml(&text)["merkeb-deploy"];
        assert_eq!(job["stage"].as_str(), Some("deploy"));
        assert_eq!(job["image"].as_str(), Some(IMAGE));
        assert_eq!(job["resource_group"].as_str(), Some("merkeb-deploy"));
        assert_eq!(
            job["rules"][0]["if"].as_str(),
            Some(
                "$CI_COMMIT_BRANCH == \"release/1\" && ($CI_PIPELINE_SOURCE == \"push\" || $CI_PIPELINE_SOURCE == \"web\")"
            )
        );
        // What YAML hands on is, to the letter, what was to be run.
        assert_eq!(
            script(&job["script"])
                .iter()
                .map(|line| line.trim_end_matches('\n'))
                .collect::<Vec<_>>(),
            commands("apps/shop", "https://203.0.113.10:8443", Some(CERT))
        );
        assert!(!text.contains('\t'));
    }

    #[test]
    fn merge_requests_get_a_preview_and_a_job_that_deletes_it() {
        let server = "https://203.0.113.10:8443";
        let text = gitlab_job("main", "deploy", "apps/shop", server, Some(CERT), true);
        assert!(gitlab_has_previews(&text));
        assert!(!text.contains('\t'));
        // The job for pushes is what it is without previews.
        assert!(text.starts_with(&gitlab_job(
            "main",
            "deploy",
            "apps/shop",
            server,
            Some(CERT),
            false
        )));
        let all = yaml(&text);
        assert_eq!(all.as_mapping().unwrap().len(), 3);
        let rule = "$CI_PIPELINE_SOURCE == \"merge_request_event\" && $CI_MERGE_REQUEST_SOURCE_PROJECT_ID == $CI_PROJECT_ID";
        let run = |job: &Value| -> Vec<String> {
            script(&job["script"])
                .iter()
                .map(|line| line.trim_end_matches('\n').to_string())
                .collect()
        };
        let deploy = commands("apps/shop", server, Some(CERT));
        let common = &deploy[..deploy.len() - 2];

        let preview = &all["merkeb-preview"];
        assert_eq!(preview["stage"].as_str(), Some("deploy"));
        assert_eq!(preview["image"].as_str(), Some(IMAGE));
        assert_eq!(preview["rules"].as_sequence().unwrap().len(), 1);
        assert_eq!(preview["rules"][0]["if"].as_str(), Some(rule));
        assert!(preview["rules"][0].get("when").is_none());
        assert_eq!(
            preview["resource_group"].as_str(),
            Some("merkeb-preview-mr-$CI_MERGE_REQUEST_IID")
        );
        assert_eq!(
            preview["environment"]["name"].as_str(),
            Some("merkeb-preview/mr-$CI_MERGE_REQUEST_IID")
        );
        assert_eq!(
            preview["environment"]["url"].as_str(),
            Some("$MERKEB_PREVIEW_URL")
        );
        assert_eq!(
            preview["environment"]["on_stop"].as_str(),
            Some("merkeb-preview-stop")
        );
        assert_eq!(
            preview["artifacts"]["reports"]["dotenv"].as_str(),
            Some("merkeb-preview.env")
        );
        let ran = run(preview);
        assert_eq!(&ran[..common.len()], common);
        assert_eq!(
            &ran[common.len()..],
            [
                "export MERKEB_PREVIEW_ENV=\"$CI_PROJECT_DIR/merkeb-preview.env\"",
                "cd 'apps/shop'",
                "merkeb deploy --preview \"mr-$CI_MERGE_REQUEST_IID\"",
                "[ -s \"$CI_PROJECT_DIR/merkeb-preview.env\" ] || echo \"MERKEB_PREVIEW_URL=$CI_MERGE_REQUEST_PROJECT_URL/-/merge_requests/$CI_MERGE_REQUEST_IID\" > \"$CI_PROJECT_DIR/merkeb-preview.env\"",
            ]
        );

        let stop = &all["merkeb-preview-stop"];
        assert_eq!(stop["stage"].as_str(), Some("deploy"));
        assert_eq!(stop["rules"].as_sequence().unwrap().len(), 1);
        assert_eq!(stop["rules"][0]["if"].as_str(), Some(rule));
        assert_eq!(stop["rules"][0]["when"].as_str(), Some("manual"));
        assert_eq!(stop["rules"][0]["allow_failure"].as_bool(), Some(true));
        assert_eq!(stop["resource_group"], preview["resource_group"]);
        assert_eq!(stop["environment"]["name"], preview["environment"]["name"]);
        assert_eq!(stop["environment"]["action"].as_str(), Some("stop"));
        let ran = run(stop);
        assert_eq!(&ran[..common.len()], common);
        assert_eq!(
            &ran[common.len()..],
            [
                "cd 'apps/shop'",
                "merkeb preview delete \"mr-$CI_MERGE_REQUEST_IID\" --yes",
            ]
        );
        // What a merge request is called is a name a preview may have.
        assert!(shared::preview_label_ok("mr-1"));
        assert!(shared::preview_label_ok("mr-12345678901234567"));

        // In the root of a repository, in a stage of its own naming.
        let text = gitlab_job("main", "ship it", "", server, None, true);
        let all = yaml(&text);
        assert_eq!(all["merkeb-preview"]["stage"].as_str(), Some("ship it"));
        assert_eq!(
            all["merkeb-preview-stop"]["stage"].as_str(),
            Some("ship it")
        );
        assert_eq!(
            run(&all["merkeb-preview-stop"]).last().map(String::as_str),
            Some("merkeb preview delete \"mr-$CI_MERGE_REQUEST_IID\" --yes")
        );
        assert!(
            !run(&all["merkeb-preview"])
                .iter()
                .any(|line| line.starts_with("cd "))
        );
    }

    #[test]
    fn a_workflow_that_lets_no_merge_request_through_is_noticed() {
        assert!(!gitlab_shuts_merge_requests_out(None));
        assert!(!gitlab_shuts_merge_requests_out(Some(
            "check:\n  script:\n    - \"true\"\n"
        )));
        assert!(gitlab_shuts_merge_requests_out(Some(
            "workflow:\n  rules:\n    - if: $CI_COMMIT_BRANCH\ncheck:\n  script:\n    - \"true\"\n"
        )));
        assert!(!gitlab_shuts_merge_requests_out(Some(
            "workflow:\n  rules:\n    - if: '$CI_PIPELINE_SOURCE == \"merge_request_event\"'\n    - if: $CI_COMMIT_BRANCH\n"
        )));
        // A workflow that only names the pipelines shuts nothing out.
        assert!(!gitlab_shuts_merge_requests_out(Some(
            "workflow:\n  name: 'Pipeline for $CI_COMMIT_BRANCH'\n"
        )));
    }

    #[test]
    fn the_deploy_goes_in_a_stage_the_pipeline_has() {
        assert_eq!(gitlab_stage(None), "deploy");
        assert_eq!(gitlab_stage(Some("build:\n  script: make\n")), "deploy");
        assert_eq!(
            gitlab_stage(Some("stages:\n  - build\n  - deploy\n  - notify\n")),
            "deploy"
        );
        assert_eq!(gitlab_stage(Some("stages: [build, test, ship]\n")), "ship");
        assert_eq!(
            gitlab_stage(Some("stages:\n  - check\n  - publish\n  - .post\n")),
            "publish"
        );
    }

    #[test]
    fn gitlabs_file_is_made_to_include_the_job_and_nothing_else_changes() {
        // None there: one that only includes.
        let fresh = with_include(None).unwrap();
        assert_eq!(
            yaml(&fresh)["include"][0]["local"].as_str(),
            Some(GITLAB_JOB)
        );
        assert_eq!(without_include(&fresh), None);
        // Asked twice, it is included once.
        assert_eq!(with_include(Some(&fresh)).as_deref(), Some(fresh.as_str()));

        for existing in [
            "# ours\nstages: [build]\nbuild:\n  stage: build\n  script:\n    - make\n",
            "include:\n  - local: 'ci/lint.yml'\n  - template: Jobs/Build.gitlab-ci.yml\n\nbuild:\n  script: make\n",
            "build:\n  script: make\n\ninclude:\n- project: 'ada/ci'\n  file: '/all.yml'\n",
            "build:\r\n  script: make\r\n",
        ] {
            let added = with_include(Some(existing)).unwrap_or_else(|| panic!("{existing}"));
            let included = yaml(&added)["include"]
                .as_sequence()
                .unwrap()
                .iter()
                .filter(|one| one["local"].as_str() == Some(GITLAB_JOB))
                .count();
            assert_eq!(included, 1, "{added}");
            // Taken out again, the file is to the letter what it was.
            assert_eq!(
                without_include(&added).as_deref(),
                Some(existing),
                "{added}"
            );
        }
        // Written another way, it is left alone.
        for existing in [
            "include: 'ci/lint.yml'\nbuild:\n  script: make\n",
            "include: ['ci/lint.yml']\n",
            "include:\n  local: 'ci/lint.yml'\n",
            "this is: [not yaml\n",
        ] {
            assert_eq!(with_include(Some(existing)), None, "{existing}");
        }
    }

    #[test]
    fn a_bitbucket_file_of_our_own_says_in_yaml_what_was_meant() {
        let text = bitbucket_with(None, "main", &step).unwrap();
        let steps = &yaml(&text)["pipelines"]["branches"]["main"];
        assert_eq!(steps.as_sequence().unwrap().len(), 1);
        let ours = &steps[0]["step"];
        assert_eq!(ours["name"].as_str(), Some(STEP_NAME));
        assert_eq!(ours["image"].as_str(), Some(IMAGE));
        assert_eq!(
            script(&ours["script"])
                .iter()
                .map(|line| line.trim_end_matches('\n'))
                .collect::<Vec<_>>(),
            commands("apps/shop", "https://203.0.113.10:8443", Some(CERT))
        );
        assert_eq!(bitbucket_without(&text), Without::Nothing);
        // Written again, for another branch: one step, under that branch.
        let moved = bitbucket_with(Some(&text), "release/2", &step).unwrap();
        let branches = yaml(&moved)["pipelines"]["branches"].clone();
        assert!(branches.get("main").is_none(), "{moved}");
        assert_eq!(branches["release/2"].as_sequence().unwrap().len(), 1);
        assert_eq!(moved.matches(BEGIN).count(), 1);
    }

    #[test]
    fn the_step_is_added_to_a_bitbucket_file_only_where_nothing_else_changes() {
        for (existing, steps_for_main) in [
            // The branch has steps: ours is the last of them.
            (
                "image: node:20\n\npipelines:\n  branches:\n    main:\n      - step:\n          name: Test\n          script:\n            - npm test\n    staging:\n      - step:\n          script:\n            - npm run stage\n  pull-requests:\n    '**':\n      - step:\n          script:\n            - npm test\n",
                2,
            ),
            // Other branches only: the branch gets an entry of its own.
            (
                "pipelines:\n  branches:\n    staging:\n      - step:\n          script:\n            - make\n",
                1,
            ),
            // No branches at all, and no `default`.
            (
                "pipelines:\n    custom:\n        nightly:\n            - step:\n                script:\n                    - make nightly\n",
                1,
            ),
            // No pipelines.
            (
                "image: node:20\ndefinitions:\n  caches:\n    npm: ~/.npm\n",
                1,
            ),
            // Deeper than usual, quoted, with comments and Windows line ends.
            (
                "pipelines:\r\n    branches:\r\n        'main':   # what is released\r\n            - step:\r\n                script:\r\n                    - make\r\n        # the rest\r\n",
                2,
            ),
        ] {
            let added = bitbucket_with(Some(existing), "main", &step)
                .unwrap_or_else(|| panic!("not added to:\n{existing}"));
            let steps = yaml(&added)["pipelines"]["branches"]["main"].clone();
            let steps = steps.as_sequence().unwrap();
            assert_eq!(steps.len(), steps_for_main, "{added}");
            assert_eq!(
                steps.last().unwrap()["step"]["name"].as_str(),
                Some(STEP_NAME),
                "{added}"
            );
            // Taken out again, the file is to the letter what it was.
            assert_eq!(
                bitbucket_without(&added),
                Without::Changed(existing.to_string()),
                "{added}"
            );
            // Asked a second time, there is still one step.
            let again = bitbucket_with(Some(&added), "main", &step).unwrap();
            assert_eq!(again, added);
        }
        for existing in [
            // `default` runs for the branch now: an entry would take it away.
            "pipelines:\n  default:\n    - step:\n        script:\n          - make\n",
            "pipelines:\n  default:\n    - step:\n        script:\n          - make\n  branches:\n    staging:\n      - step:\n          script:\n            - make\n",
            // So may a pattern.
            "pipelines:\n  branches:\n    '{main,staging}':\n      - step:\n          script:\n            - make\n",
            "pipelines:\n  branches:\n    '**':\n      - step:\n          script:\n            - make\n",
            // Written in ways that are not added to.
            "pipelines:\n  branches:\n    main: *release\n",
            "pipelines: {branches: {main: [{step: {script: [make]}}]}}\n",
            "pipelines:\n  branches:\n    main:\n    - step:\n        script:\n          - make\n",
            "pipelines:\n\tbranches:\n\t\tmain:\n\t\t\t- step:\n\t\t\t\t\tscript:\n\t\t\t\t\t\t- make\n",
            "this is: [not yaml\n",
        ] {
            assert_eq!(
                bitbucket_with(Some(existing), "main", &step),
                None,
                "{existing}"
            );
        }
        // And a file that never had the step is not touched by taking it out.
        assert_eq!(
            bitbucket_without("pipelines:\n  default: []\n"),
            Without::Same
        );
    }
}
