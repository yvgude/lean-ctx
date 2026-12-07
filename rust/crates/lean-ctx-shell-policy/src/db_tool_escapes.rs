// SPDX-License-Identifier: Apache-2.0
//! Shell escapes of allowlisted tools that are not interpreters (#2310).
//!
//! `sqlite3` is in the default allowlist, and its dot-commands `.shell`,
//! `.system`, `.once |cmd` and `.load` (and `load_extension()`) run any
//! program: `sqlite3 x.db ".shell id"` is the same as `sh -c id`, which the
//! inline-script check blocks. sqlite3's safe mode (`-safe`, SQLite 3.37+)
//! turns all of them off for every input, the SQL operands, `-cmd` and
//! standard input alike. So sqlite3 runs only with `-safe` and options from a
//! list that cannot start code before or around it. Writing to the database
//! stays allowed, as it is for `psql` and `mysql`.
//!
//! `psql` and `mysql` (also in the default allowlist) have no safe mode.
//! Their inline programs (`psql -c`, `mysql -e`) are checked for the client
//! commands that run a program: `\!`, psql's backquotes and pipes (`\o |cmd`,
//! `\o :var`, `\g |cmd`, `\w |cmd`), `COPY … TO/FROM PROGRAM` on client or
//! server, and mysql's `system`. mysql/mariadb also refuse the options that
//! load a plugin, run a pager or read an option file (`--plugin-dir`,
//! `--default-auth`, `--pager`, `--defaults-file`, `--login-path`, …); the
//! client startup files and pagers named by the environment (`PSQLRC`,
//! `OPENSSL_CONF`, …) are blocked with the other environment side doors. A script file or
//! standard input stays as unchecked as an `awk -f` program file.
//!
//! `openssl` is not in the default allowlist. When a user allows it, it keeps
//! everything but the options that load code into it: an engine, a provider
//! or a config file (which can name either).

use crate::ShellError;

/// `arg` without the quotes around it.
fn unquoted(arg: &str) -> &str {
    arg.trim_matches(|c| matches!(c, '"' | '\''))
}

/// sqlite3 options that take no value and start no code.
const SQLITE_BARE: &[&str] = &[
    "safe", "readonly", "batch", "bail", "header", "noheader", "echo", "json", "csv", "box",
    "table", "markdown", "line", "list", "column", "quote", "tabs", "html", "ascii", "nofollow",
    "stats", "version", "help",
];

/// sqlite3 options that take one value and start no code.
const SQLITE_VALUED: &[&str] = &["separator", "newline", "nullvalue", "escape"];

/// Why `args` (sqlite3's arguments) may run a program, or `None` when they
/// run in safe mode with known options only.
fn sqlite3_escape(args: &[String]) -> Option<String> {
    let mut safe = false;
    let mut i = 0;
    while i < args.len() {
        let a = unquoted(&args[i]);
        let name = a.strip_prefix("--").or_else(|| a.strip_prefix('-'));
        match name {
            // An option's value is never read as an option: `-separator -safe`
            // does not turn safe mode on.
            Some(n) if SQLITE_VALUED.contains(&n) => i += 2,
            Some(n) if SQLITE_BARE.contains(&n) => {
                safe |= n == "safe";
                i += 1;
            }
            Some(n) if !n.is_empty() => {
                return Some(format!("the option '{a}'"));
            }
            // A `file:` URI can pick a VFS or other open flags.
            _ if a.starts_with("file:") => return Some(format!("the database URI '{a}'")),
            _ => i += 1,
        }
    }
    (!safe).then(|| "no -safe".to_string())
}

/// Checks a `sqlite3` command line (`args` without the program).
pub(super) fn check_sqlite3(args: &[String]) -> Result<(), ShellError> {
    match sqlite3_escape(args) {
        None => Ok(()),
        Some(why) => Err(format!(
            "[BLOCKED — DO NOT RETRY] 'sqlite3' with {why} is blocked: its dot-commands \
             (.shell, .system, .load) run programs the shell allowlist cannot check. Run it \
             in safe mode: sqlite3 -safe [-readonly] [-json|-csv|-header|…] <db> \"<sql>\".\n\
             This is a permanent security restriction."
        )
        .into()),
    }
}

/// openssl options that load code: an engine, a provider, or a config file
/// that can name either.
const OPENSSL_CODE_OPTIONS: &[&str] = &[
    "engine",
    "keygen_engine",
    "ssl_client_engine",
    "provider",
    "provider-path",
    "config",
];

/// Checks an `openssl` command line (`args` without the program).
pub(super) fn check_openssl(args: &[String]) -> Result<(), ShellError> {
    let sub = args.first().map_or("", |a| unquoted(a));
    let loader = if sub == "engine" {
        Some("the 'engine' command".to_string())
    } else {
        args.iter().skip(1).map(|a| unquoted(a)).find_map(|a| {
            let name = a.strip_prefix("--").or_else(|| a.strip_prefix('-'))?;
            let name = name.split('=').next().unwrap_or(name);
            OPENSSL_CODE_OPTIONS
                .contains(&name)
                .then(|| format!("the option '{a}'"))
        })
    };
    match loader {
        None => Ok(()),
        Some(what) => Err(format!(
            "[BLOCKED — DO NOT RETRY] 'openssl' with {what} is blocked: it loads an engine, \
             provider or config file, code the shell allowlist cannot check.\n\
             This is a permanent security restriction."
        )
        .into()),
    }
}

/// The inline programs of a `psql` (`-c`) or `mysql` (`-e`) command line.
fn inline_programs<'a>(args: &'a [String], short: &str, long: &str) -> Vec<&'a str> {
    let long_eq = format!("{long}=");
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = unquoted(&args[i]);
        if a == short || a == long {
            if let Some(v) = args.get(i + 1) {
                out.push(unquoted(v));
            }
            i += 2;
            continue;
        }
        if let Some(v) = a.strip_prefix(long_eq.as_str()) {
            out.push(v);
        } else if let Some(v) = a
            .strip_prefix(short)
            .filter(|v| !v.is_empty() && !a.starts_with("--"))
        {
            out.push(v);
        }
        i += 1;
    }
    out
}

/// The client command in `program` that runs a program, if any.
fn client_escape(program: &str, mysql: bool) -> Option<&'static str> {
    if program.contains("\\!") {
        return Some("'\\!'");
    }
    let lower = program.to_ascii_lowercase();
    if mysql {
        let runs = lower
            .split(|c| matches!(c, ';' | '\n'))
            .any(|stmt| stmt.split_whitespace().next() == Some("system"));
        return runs.then_some("'system'");
    }
    // psql runs a backquoted argument of a meta-command (`\set x `id``,
    // `\echo `id``) through the shell.
    if program.contains('`') {
        return Some("a backquoted command");
    }
    // psql: `\o |cmd`, `\g |cmd`, `\w |cmd` and their long names pipe into a
    // program; so does a variable (`\o :a`) that an earlier `\set a '|cmd'`,
    // possibly in another `-c`, filled with a pipe.
    let piped = lower.split('\\').skip(1).any(|meta| {
        let mut parts = meta.splitn(2, |c: char| c.is_whitespace() || c == '|');
        let name = parts.next().unwrap_or_default();
        let rest = meta[name.len()..].trim_start();
        matches!(name, "o" | "out" | "g" | "gx" | "w" | "write")
            && (rest.starts_with('|') || rest.starts_with(':'))
    });
    if piped {
        return Some("a '\\o', '\\g' or '\\w' pipe");
    }
    // `\copy … program` runs it on the client, `COPY … TO/FROM PROGRAM` on the
    // database server.
    let words: Vec<&str> = lower
        .split(|c: char| c.is_whitespace() || matches!(c, ';' | '(' | ')'))
        .filter(|w| !w.is_empty())
        .collect();
    let copy_program = words.windows(2).any(|w| {
        matches!(w[0], "to" | "from") && w[1].trim_matches(|c| matches!(c, '"' | '\'')) == "program"
    });
    copy_program.then_some("'copy … program'")
}

/// mysql/mariadb options that load code (an auth or other client plugin),
/// run a program (the pager) or read an option file that can set either.
const MYSQL_CODE_OPTIONS: &[&str] = &[
    "plugin-dir",
    "default-auth",
    "pager",
    "defaults-file",
    "defaults-extra-file",
    "defaults-group-suffix",
    "login-path",
    "init-command",
];

/// The mysql option among `args` that loads or runs code, if any. The client
/// takes `_` for `-`, the `loose-` and `maximum-` prefixes, and any unique
/// prefix of a long option (`--default-a`, `--pag`), so a name of three or
/// more characters that starts one of these options counts as it.
fn mysql_code_option(args: &[String]) -> Option<String> {
    args.iter().map(|a| unquoted(a)).find_map(|a| {
        let raw = a.strip_prefix("--")?;
        let name = raw.split('=').next().unwrap_or(raw).replace('_', "-");
        let name = name
            .strip_prefix("loose-")
            .or_else(|| name.strip_prefix("maximum-"))
            .unwrap_or(&name);
        (name.len() >= 3 && MYSQL_CODE_OPTIONS.iter().any(|o| o.starts_with(name)))
            .then(|| format!("the option '{a}'"))
    })
}

/// Checks a `psql` or `mysql` command line (`args` without the program).
pub(super) fn check_sql_client(base: &str, args: &[String]) -> Result<(), ShellError> {
    let mysql = base != "psql";
    let (short, long) = if mysql {
        ("-e", "--execute")
    } else {
        ("-c", "--command")
    };
    let escape = inline_programs(args, short, long)
        .into_iter()
        .find_map(|program| client_escape(program, mysql).map(str::to_string))
        .or_else(|| if mysql { mysql_code_option(args) } else { None });
    match escape {
        None => Ok(()),
        Some(what) => Err(format!(
            "[BLOCKED — DO NOT RETRY] '{base}' with {what} is blocked: it runs or loads \
             code the shell allowlist cannot check. Run that program as its own command.\n\
             This is a permanent security restriction."
        )
        .into()),
    }
}
