// SPDX-License-Identifier: Apache-2.0
use super::heredoc::strip_for_analysis;
use super::lexer::{Expansion, lex};
use super::{ShellError, effective_allowlist, extract_base_from_segment};

/// $(), backticks, <() in arguments: a substituted command runs like any other,
/// so it is gated like one (GHSA-rxv5-4c3x-g4q6 E, owner decision 26.10.;
/// replaces the warn-only default of #1024). Whether a violation blocks or only
/// warns is decided by the shell security mode in `check_shell_allowlist`.
///
/// `command` is the raw line (line continuations normalized, nothing else
/// stripped): the scanner below reads heredocs and comments itself, so a
/// pre-stripped line would hide the lines after a quoted heredoc operator.
pub fn check_substitution_in_args(command: &str) -> Result<(), ShellError> {
    if !has_expanding_substitution_in_args(command) {
        return Ok(());
    }

    // Extract inner commands from $(...) and check against allowlist + builtins.
    // Only warn/block if the inner command is genuinely non-allowlisted (#1024).
    let mut inner_cmds = extract_substitution_commands(command)?;
    // GH #2132: a `case` inside a substitution ends the raw scan at its first
    // pattern `)`, which yields a `case …` fragment and misses the arm bodies.
    // Scan the case-rewritten text as well, so the bodies are what gets
    // checked; the raw scan stays, since it alone still sees substitutions in
    // the case subject and patterns, which the rewrite drops. If the rewrite
    // fails, the fragment keeps flagging `case` as before. The case parser
    // knows quotes but not comments, so the line is read both as it is and
    // without its comments, and the bodies of both readings are checked. A
    // `case` in a substitution that either reading cannot parse is refused:
    // its bodies would go unchecked in every mode.
    let commentless = super::enforcement::without_comments(command)?;
    let has_case_fragment = inner_cmds.iter().any(|inner| is_case_fragment(inner));
    let mut readings = vec![command];
    if *commentless != *command {
        readings.push(&commentless);
    }
    let mut body_cmds = Vec::new();
    let mut lines = vec![std::borrow::Cow::Borrowed(command)];
    for reading in readings {
        match super::rewrite_case_constructs(reading) {
            Ok(rewritten) if rewritten != reading => {
                body_cmds.extend(extract_substitution_commands(&rewritten)?);
                lines.push(rewritten.into());
            }
            Err(err) if has_case_fragment => return Err(err),
            Ok(_) | Err(_) => {}
        }
    }
    if !body_cmds.is_empty() {
        inner_cmds.retain(|inner| !is_case_fragment(inner));
        inner_cmds.extend(body_cmds);
    }
    if inner_cmds.is_empty() {
        return Ok(());
    }

    // GHSA-rxv5-4c3x-g4q6 E: a substituted command executes like any other, so
    // the rules that hold regardless of allowlist membership (eval/exec/source,
    // interpreter inline code, dangerous flags, blocked inline env) apply to it
    // in every mode — `echo "$(bash -c '…')"` must not run what `bash -c '…'`
    // may not.
    for inner in &inner_cmds {
        super::enforcement::check_unconditional_blocked_only(inner)?;
    }

    // Judged one by one, a command does not see the `cd` before it.
    let changes_directory = |line: &str| {
        ["cd", "chdir", "pushd", "popd"]
            .iter()
            .any(|change| line.contains(change))
    };
    for line in lines.iter().filter(|line| changes_directory(line)) {
        for body in substitution_bodies(line)? {
            if changes_directory(&body) {
                super::enforcement::check_substituted_line(&body, line)?;
            }
        }
        super::enforcement::check_substitutions_after_cd(line)?;
    }

    // With an allowlist, each substituted command goes through the very
    // checker a top-level segment does (`check_all_segments`): allowlist
    // entry, wrapper targets, dangerous flags, self-reconfiguration, `trap`/
    // `hash -p`/`enable -f`. It used to check the base name only.
    let allowlist = effective_allowlist();
    if allowlist.is_empty() {
        return Ok(());
    }
    let scoping = lean_ctx::core::config::shell_policy::config().shell_allowlist_subcommand_scoping;
    let allowlist = super::enforcement::Allowlist::new(allowlist, scoping);
    let gated = |err: ShellError| {
        ShellError::from(format!(
            "[BLOCKED — DO NOT RETRY] Command substitution runs a command that is gated \
             like one at the top level: {}\n\
             Command: {command}",
            err.message()
                .trim_start_matches("[BLOCKED — DO NOT RETRY] ")
        ))
    };
    // `for f in …`, `done` and `fi` name no command, so alone they would be an
    // empty one. A body with such a segment is judged as a whole as well: only
    // there does a command in the loop meet the loop's variable, and the
    // redirection after `done` the commands before it.
    let (control, commands): (Vec<_>, Vec<_>) = inner_cmds
        .iter()
        .partition(|inner| super::compound::is_control_flow_only(inner));
    for inner in commands {
        super::enforcement::check_all_segments(inner, &allowlist).map_err(gated)?;
    }
    if control.is_empty() {
        return Ok(());
    }
    for line in &lines {
        for body in substitution_bodies(line)? {
            let segments = super::compound::call_operator_segments(&body)?;
            // Cut short at its first pattern; the rewritten line has it whole.
            let cut = lines.len() > 1
                && segments
                    .iter()
                    .any(|(segment, _)| is_case_fragment(segment));
            if !cut
                && segments
                    .iter()
                    .any(|(segment, _)| super::compound::is_control_flow_only(segment))
            {
                super::enforcement::check_substituted_script(&body, &allowlist).map_err(gated)?;
            }
        }
    }
    Ok(())
}

/// Whether `segment` is a piece of a `case` construct, also behind a keyword
/// (`do case $f in a`).
fn is_case_fragment(segment: &str) -> bool {
    matches!(
        extract_base_from_segment(super::compound::without_intro_keywords(segment)).as_str(),
        "case" | "esac"
    )
}

/// The commands every expanding substitution in `command` runs, recursively.
///
/// A substitution body is a script of its own: heredoc bodies in it are
/// stdin data and comments are no commands, so both are stripped before the
/// body is split into commands (`git commit -m "$(cat <<EOF … EOF)"` must not
/// turn a commit message line into a command). Substitutions nested in the
/// body — including those in an unquoted heredoc body, which do expand — are
/// found by the recursive scan of the unstripped body.
fn extract_substitution_commands(command: &str) -> Result<Vec<String>, ShellError> {
    let mut results = Vec::new();
    for body in substitution_bodies(command)? {
        // Split like a top-level line, so a PowerShell call operator
        // keeps its target a command (`$(& 'x')`), never an inert string.
        for (segment, call) in super::compound::call_operator_segments(&body)? {
            results.push(if call {
                format!("& {segment}")
            } else {
                segment
            });
        }
    }
    Ok(results)
}

/// The script every expanding substitution in `command` runs, recursively,
/// each before the ones nested in it.
pub(super) fn substitution_bodies(command: &str) -> Result<Vec<String>, ShellError> {
    let mut results = Vec::new();
    for body in direct_bodies(command)? {
        results.push(strip_for_analysis(&body, false, true));
        results.extend(substitution_bodies(&body)?);
    }
    Ok(results)
}

/// The scripts the substitutions of `command` run, without the ones nested
/// in them.
pub(super) fn direct_bodies(command: &str) -> Result<Vec<String>, ShellError> {
    let mut results = Vec::new();
    for Expansion { body, arithmetic } in lex(command).expansions {
        // `$(( expr ))` / `(( expr ))` is arithmetic (#1664, bash's rule as in
        // #2134): it runs nothing itself, only the substitutions inside it.
        let bodies = if arithmetic {
            super::compound::arithmetic_substitutions(&body, command)?
        } else {
            vec![std::borrow::Cow::Borrowed(&*body)]
        };
        for body in bodies {
            let trimmed = body.trim();
            if trimmed.is_empty() {
                continue;
            }
            results.push(trimmed.to_string());
        }
    }
    Ok(results)
}

/// Check for $(), backticks, <(, >( wherever the shell would expand them —
/// unquoted, inside double quotes, or in an unquoted heredoc body (single
/// quotes, `$'…'`, a backslash and a quoted heredoc inhibit expansion).
/// `git commit -m "$(cat f)"` expands; `grep '$(x)' f` does not. Command
/// position is scanned too: a substitution there is blocked earlier by
/// `has_dangerous_patterns`, and one in a redirect target right after a
/// subshell (`(true)>$(cmd)`) must be found without any space before it.
pub(crate) fn has_expanding_substitution_in_args(command: &str) -> bool {
    !lex(command).expansions.is_empty()
}
