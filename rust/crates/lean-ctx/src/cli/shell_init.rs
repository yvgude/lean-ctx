// SPDX-License-Identifier: Apache-2.0
macro_rules! qprintln {
    ($($t:tt)*) => {
        if !super::quiet_enabled() {
            println!($($t)*);
        }
    };
}

mod hook_refresh;
pub use hook_refresh::refresh_installed_shell_hooks;
use hook_refresh::write_lc_path_shims;

pub fn print_hook_stdout(shell: &str) {
    let binary = lean_ctx::core::portable_binary::stable_shell_binary(
        &lean_ctx::core::portable_binary::resolve_portable_binary(),
    );
    let binary = hook_binary_for_shell(shell, &binary);

    let code = match shell {
        "bash" | "zsh" => generate_hook_posix(&binary),
        "fish" => generate_hook_fish(&binary),
        "powershell" | "pwsh" => generate_hook_powershell(&binary),
        _ => {
            tracing::error!("lean-ctx: unsupported shell '{shell}'");
            eprintln!("Supported: bash, zsh, fish, powershell");
            std::process::exit(1);
        }
    };
    print!("{code}");
}

/// Pick the executable-path form to embed in a generated shell hook.
///
/// bash/zsh/fish (incl. Git Bash / MSYS on Windows) source the hook and invoke
/// the binary from a POSIX shell, so on Windows they need the MSYS `/c/...`
/// form. PowerShell and `pwsh` execute the path via the `&` call operator and
/// cannot run an MSYS `/c/...` path (#518); they get the native path unchanged.
/// On Unix `to_bash_compatible_path` is a no-op, so all shells are unaffected.
fn hook_binary_for_shell(shell: &str, binary: &str) -> String {
    match shell {
        "powershell" | "pwsh" => binary.to_string(),
        _ => lean_ctx_hooks::hooks::to_bash_compatible_path(binary),
    }
}

/// Replaces `base`, the text the caller read from the shell rc file `path`
/// (`None`: no file), with `content`. Refused when the file changed since. A
/// linked rc file (a dotfiles repository) is written through its link.
pub(super) fn write_shell_config(
    path: &std::path::Path,
    base: Option<&str>,
    content: &str,
) -> Result<(), String> {
    if let Some(bak) = lean_ctx::config_io::write_edited_keep_mode(path, base, content)? {
        qprintln!("  Backup: {}", bak.display());
    }
    Ok(())
}

/// Directory for config artifacts written by `init`/`setup` — shell hooks and
/// `env.sh`. These are config files (RO-safe), so they live in [`config_dir`]
/// (GH #408). For legacy/mixed installs `config_dir()` collapses onto the same
/// single directory as before, so this is a no-op there.
pub(super) fn config_artifact_dir() -> Option<std::path::PathBuf> {
    lean_ctx::core::paths::config_dir().ok()
}

pub(super) fn write_hook_file(filename: &str, content: &str) -> Option<std::path::PathBuf> {
    let dir = config_artifact_dir()?;
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join(filename);
    match std::fs::write(&path, content) {
        Ok(()) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644));
            }
            Some(path)
        }
        Err(e) => {
            tracing::error!("Error writing {}: {e}", path.display());
            None
        }
    }
}

pub(super) fn resolved_hook_dir_display() -> String {
    config_artifact_dir().map_or_else(
        || "$HOME/.config/lean-ctx".to_string(),
        |p| p.to_string_lossy().to_string(),
    )
}

fn source_line_posix(shell_ext: &str) -> String {
    let mut dir = resolved_hook_dir_display();
    // Git Bash / MSYS expects /c/... style paths in bashrc/zshrc.
    if cfg!(windows) {
        dir = lean_ctx_hooks::hooks::to_bash_compatible_path(&dir);
    }
    format!(
        "# lean-ctx shell hook — begin\n\
         if [ -f \"{dir}/shell-hook.{shell_ext}\" ]; then\n\
           . \"{dir}/shell-hook.{shell_ext}\"\n\
         fi\n\
         # lean-ctx shell hook — end\n"
    )
}

fn source_line_fish() -> String {
    let mut dir = resolved_hook_dir_display();
    // Fish on Windows (MSYS) also expects /c/... style paths.
    if cfg!(windows) {
        dir = lean_ctx_hooks::hooks::to_bash_compatible_path(&dir);
    }
    format!(
        "# lean-ctx shell hook — begin\n\
         if test -f \"{dir}/shell-hook.fish\"\n\
           source \"{dir}/shell-hook.fish\"\n\
         end\n\
         # lean-ctx shell hook — end\n"
    )
}

fn source_line_powershell() -> String {
    let dir = resolved_hook_dir_display();
    let dir_ps = dir.replace('/', "\\");
    format!(
        "# lean-ctx shell hook — begin\n\
         $leanCtxHook = \"{dir_ps}\\shell-hook.ps1\"\n\
         if ((Test-Path $leanCtxHook) -and -not [Console]::IsOutputRedirected) {{ . $leanCtxHook }}\n"
    )
}

fn upsert_source_line(rc_path: &std::path::Path, source_line: &str) {
    let base = match lean_ctx::config_io::read_existing_config(rc_path) {
        Ok(base) => base,
        Err(e) => {
            print_shell_write_error(rc_path, source_line, &e);
            return;
        }
    };
    let (updated, done) = match base.as_deref() {
        Some(existing) if existing.contains(source_line.trim()) => return,
        Some(existing) => {
            // Remove any legacy blocks and one-liner source lines, then append our canonical block.
            let cleaned = remove_lean_ctx_block(existing);
            let cleaned = cleaned
                .lines()
                .filter(|line| line.trim() != "lean-ctx shell hook")
                .collect::<Vec<_>>()
                .join("\n");
            let cleaned = if cleaned.ends_with('\n') {
                cleaned
            } else {
                format!("{cleaned}\n")
            };
            (
                format!("{cleaned}{source_line}"),
                "Updated lean-ctx hook in",
            )
        }
        None => (source_line.to_string(), "Added lean-ctx hook to"),
    };
    match write_shell_config(rc_path, base.as_deref(), &updated) {
        Ok(()) => qprintln!("{done} {}", rc_path.display()),
        Err(e) => print_shell_write_error(rc_path, source_line, &e),
    }
}

fn print_shell_write_error(rc_path: &std::path::Path, source_line: &str, err: &str) {
    eprintln!();
    eprintln!("  \x1B[33m⚠ Cannot write to {}\x1B[0m", rc_path.display());
    eprintln!("    Error: {err}");
    // nix-darwin and Home Manager link the rc file into the read-only store.
    let read_only = std::fs::metadata(rc_path).is_ok_and(|m| m.permissions().readonly());
    eprintln!();
    if read_only {
        eprintln!("    Your shell config is read-only (nix-darwin, Home Manager, or similar).");
        eprintln!("    Add the following to a writable shell config file manually:");
    } else {
        eprintln!("    Add the following to your shell config manually:");
    }
    eprintln!();
    for line in source_line.lines() {
        eprintln!("      {line}");
    }
    eprintln!();
    eprintln!("    Or source it from a writable file (e.g. ~/.zshrc.local):");
    eprintln!("      echo 'source ~/.zshrc.local' # (add to nix config)");
    eprintln!("      Then add the hook lines to ~/.zshrc.local");
    eprintln!();
}

pub fn generate_hook_powershell(binary: &str) -> String {
    let config = lean_ctx::core::config::Config::load();
    let activation = config.shell_activation_effective();
    let baked_default = match activation {
        lean_ctx::core::config::ShellActivation::Always => "always",
        lean_ctx::core::config::ShellActivation::AgentsOnly => "agents-only",
        lean_ctx::core::config::ShellActivation::Off => "off",
    };
    let binary_escaped = binary.replace('\\', "\\\\");
    format!(
        r#"# lean-ctx shell hook — transparent CLI compression (95+ patterns)
$_leanCtxActivation = if ($env:LEAN_CTX_SHELL_ACTIVATION) {{ $env:LEAN_CTX_SHELL_ACTIVATION }} else {{ "{baked_default}" }}
$_leanCtxShouldActivate = $false
if (-not $env:LEAN_CTX_ACTIVE -and -not $env:LEAN_CTX_DISABLED -and -not $env:LEAN_CTX_NO_HOOK) {{
  switch ($_leanCtxActivation) {{
    {{ $_ -in 'off','none','manual' }} {{ $_leanCtxShouldActivate = $false }}
    {{ $_ -in 'agents-only','agents_only','agentsonly' }} {{
      $_leanCtxShouldActivate = $env:LEAN_CTX_AGENT -or $env:CURSOR_AGENT -or $env:CLAUDECODE -or $env:CODEBUDDY -or $env:CODEX_CLI_SESSION -or $env:GEMINI_SESSION
    }}
    default {{ $_leanCtxShouldActivate = $true }}
  }}
}}
if ($_leanCtxShouldActivate) {{
  $LeanCtxBin = "{binary_escaped}"
  function _lc {{
    # A program found in several PATH folders comes back as a list; run the first.
    $nativeCmd = Get-Command $args[0] -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($env:LEAN_CTX_DISABLED -or $env:LEAN_CTX_NO_HOOK -or [Console]::IsOutputRedirected) {{
      if ($nativeCmd) {{ & $nativeCmd.Source $args[1..$args.Length] }} else {{ Write-Error "Command not found: $($args[0])" }}
      return
    }}
    # 126/127 is also the exit code of a blocked command and of a command that
    # ran, so only a binary that cannot start at all may lead to a raw run.
    # No exit code means nothing ran: PowerShell hands a file without execute
    # permission to the desktop to open, without an error.
    $failure = $null
    $global:LASTEXITCODE = $null
    try {{ & $LeanCtxBin -c @args }} catch {{ $failure = $_ }}
    $rc = $global:LASTEXITCODE
    if ($null -eq $rc -or $rc -eq 127 -or $rc -eq 126) {{
      $ErrorActionPreference = 'Continue'
      $global:LASTEXITCODE = $null
      try {{ & $LeanCtxBin --version *> $null }} catch {{ }}
      $starts = $global:LASTEXITCODE -notin $null, 126, 127
      if (-not $starts) {{
        if ($nativeCmd) {{ & $nativeCmd.Source $args[1..$args.Length] }} else {{ Write-Error "Command not found: $($args[0])" }}
        return
      }}
      $global:LASTEXITCODE = $rc
    }}
    if ($failure) {{ throw $failure }}
  }}
  function lean-ctx-raw {{
    $rest = @($args | Select-Object -Skip 1)
    $env:LEAN_CTX_RAW = '1'
    try {{ & $args[0] @rest }} finally {{ Remove-Item Env:LEAN_CTX_RAW -ErrorAction SilentlyContinue }}
  }}
  if (Get-Command lean-ctx -ErrorAction SilentlyContinue) {{
    function git {{ _lc git @args }}
    function cargo {{ _lc cargo @args }}
    function docker {{ _lc docker @args }}
    function kubectl {{ _lc kubectl @args }}
    function gh {{ _lc gh @args }}
    function pip {{ _lc pip @args }}
    function pip3 {{ _lc pip3 @args }}
    function ruff {{ _lc ruff @args }}
    function go {{ _lc go @args }}
    function curl {{ _lc curl @args }}
    function wget {{ _lc wget @args }}
    foreach ($c in @('npm','pnpm','yarn','eslint','prettier','tsc')) {{
      if (Get-Command $c -CommandType Application -ErrorAction SilentlyContinue) {{
        $body = "_lc $c `@args"
        New-Item -Path "function:$c" -Value ([scriptblock]::Create($body)) -Force | Out-Null
      }}
    }}
  }}
}}
"#
    )
}

pub fn init_powershell(binary: &str) {
    // OS-aware profile path: ~/.config/powershell on macOS/Linux (never ~/Documents,
    // which triggers a macOS TCC prompt, #356). On Windows resolve the live $PROFILE
    // so OneDrive-redirected Documents folders are honored (#558).
    let profile_path = if let Some(home) = dirs::home_dir() {
        let path = lean_ctx::shell::platform::resolve_powershell_profile_path(&home);
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        path
    } else {
        tracing::error!("Could not resolve PowerShell profile directory");
        return;
    };

    let hook_content = generate_hook_powershell(binary);

    if write_hook_file("shell-hook.ps1", &hook_content).is_some() {
        upsert_source_line(&profile_path, &source_line_powershell());
        qprintln!("  Binary: {binary}");
    }
}

/// Removes PowerShell's old block: the header and the `if … { … }` right below
/// it, up to the brace that closes it. An unclosed one stays as it is.
fn remove_lean_ctx_block_ps(content: &str) -> String {
    let mut out = String::with_capacity(content.len());
    let (mut block_from, mut depth) = (None, 0i32);
    for line in content.split_inclusive('\n') {
        if is_hook_header(line.trim()) {
            (block_from, depth) = (Some(out.len()), 0);
            out.push_str(line);
            continue;
        }
        out.push_str(line);
        let Some(from) = block_from else { continue };
        depth += line.matches('{').count() as i32;
        depth -= line.matches('}').count() as i32;
        if depth <= 0 {
            block_from = None;
            if line.trim() == "}" {
                out.truncate(from);
            }
        }
    }
    out
}

pub fn generate_hook_fish(binary: &str) -> String {
    let config = lean_ctx::core::config::Config::load();
    let activation = config.shell_activation_effective();
    let baked_default = match activation {
        lean_ctx::core::config::ShellActivation::Always => "always",
        lean_ctx::core::config::ShellActivation::AgentsOnly => "agents-only",
        lean_ctx::core::config::ShellActivation::Off => "off",
    };
    let alias_list = lean_ctx_ext::rewrite_registry::shell_alias_list();
    format!(
        "# lean-ctx shell hook — smart shell mode (track-by-default)\n\
        set -g _lean_ctx_cmds {alias_list}\n\
        \n\
        function _lc_is_agent\n\
        \tset -q LEAN_CTX_AGENT; or set -q CURSOR_AGENT; or set -q CODEX_CLI_SESSION; or set -q CLAUDECODE; or set -q CODEBUDDY; or set -q GEMINI_SESSION\n\
        end\n\
        \n\
        function _lean_ctx_notice\n\
        \tif isatty stdout; and set -q LEAN_CTX_DEBUG\n\
        \t\techo $argv\n\
        \tend\n\
        end\n\
        \n\
        # 126/127 also means blocked, or the exit of a command that ran: run raw\n\
        # only when lean-ctx cannot start at all, which `--version` tells apart.\n\
        function _lc\n\
        \tif set -q LEAN_CTX_DISABLED; or set -q LEAN_CTX_NO_HOOK\n\
        \t\tcommand $argv\n\
        \t\treturn\n\
        \tend\n\
        \tif not isatty stdout; and not _lc_is_agent\n\
        \t\tcommand $argv\n\
        \t\treturn\n\
        \tend\n\
        \t'{binary}' -t $argv\n\
        \tset -l _lc_rc $status\n\
        \tif test $_lc_rc -eq 127 -o $_lc_rc -eq 126\n\
        \t\t'{binary}' --version </dev/null >/dev/null 2>&1\n\
        \t\tif contains -- $status 126 127\n\
        \t\t\tcommand $argv\n\
        \t\t\treturn\n\
        \t\tend\n\
        \tend\n\
        \treturn $_lc_rc\n\
        end\n\
        \n\
        function _lc_compress\n\
        \tif set -q LEAN_CTX_DISABLED; or set -q LEAN_CTX_NO_HOOK\n\
        \t\tcommand $argv\n\
        \t\treturn\n\
        \tend\n\
        \tif not isatty stdout; and not _lc_is_agent\n\
        \t\tcommand $argv\n\
        \t\treturn\n\
        \tend\n\
        \t'{binary}' -c $argv\n\
        \tset -l _lc_rc $status\n\
        \tif test $_lc_rc -eq 127 -o $_lc_rc -eq 126\n\
        \t\t'{binary}' --version </dev/null >/dev/null 2>&1\n\
        \t\tif contains -- $status 126 127\n\
        \t\t\tcommand $argv\n\
        \t\t\treturn\n\
        \t\tend\n\
        \tend\n\
        \treturn $_lc_rc\n\
        end\n\
        \n\
        function lean-ctx-on\n\
        \tfor _lc_cmd in $_lean_ctx_cmds\n\
        \t\talias $_lc_cmd '_lc '$_lc_cmd\n\
        \tend\n\
        \talias k '_lc kubectl'\n\
        \tset -gx LEAN_CTX_ENABLED 1\n\
        \t_lean_ctx_notice 'lean-ctx: ON (track mode — output unchanged, token savings recorded)'\n\
        end\n\
        \n\
        function lean-ctx-off\n\
        \tfor _lc_cmd in $_lean_ctx_cmds\n\
        \t\tfunctions --erase $_lc_cmd 2>/dev/null; true\n\
        \tend\n\
        \tfunctions --erase k 2>/dev/null; true\n\
        \tset -gx LEAN_CTX_ENABLED 0\n\
        \t_lean_ctx_notice 'lean-ctx: OFF'\n\
        end\n\
        \n\
        function lean-ctx-mode\n\
        \tswitch $argv[1]\n\
        \t\tcase compress\n\
        \t\t\tfor _lc_cmd in $_lean_ctx_cmds\n\
        \t\t\t\talias $_lc_cmd '_lc_compress '$_lc_cmd\n\
        \t\t\t\tend\n\
        \t\t\talias k '_lc_compress kubectl'\n\
        \t\t\tset -gx LEAN_CTX_ENABLED 1\n\
        \t\t\t_lean_ctx_notice 'lean-ctx: COMPRESS mode (all output compressed)'\n\
        \t\tcase track\n\
        \t\t\tlean-ctx-on\n\
        \t\tcase off\n\
        \t\t\tlean-ctx-off\n\
        \t\tcase '*'\n\
        \t\t\techo 'Usage: lean-ctx-mode <track|compress|off>'\n\
        \t\t\techo '  track    — Full output, stats recorded (default)'\n\
        \t\t\techo '  compress — Compressed output for all commands'\n\
        \t\t\techo '  off      — No aliases, raw shell'\n\
        \tend\n\
        end\n\
        \n\
        function lean-ctx-raw\n\
        \tset -lx LEAN_CTX_RAW 1\n\
        \tcommand $argv\n\
        end\n\
        \n\
        # Exit status 0 = ON, 1 = OFF/DISABLED; LEAN_CTX_ENABLED=0 is OFF (#1971).\n\
        # Answers on a pipe too: an agent harness captures stdout (#2092).\n\
        function lean-ctx-status\n\
        \tif set -q LEAN_CTX_DISABLED\n\
        \t\techo 'lean-ctx: DISABLED (LEAN_CTX_DISABLED is set)'\n\
        \t\treturn 1\n\
        \telse if set -q LEAN_CTX_ENABLED; and test \"$LEAN_CTX_ENABLED\" != 0\n\
        \t\techo 'lean-ctx: ON'\n\
        \t\treturn 0\n\
        \telse\n\
        \t\techo 'lean-ctx: OFF'\n\
        \t\treturn 1\n\
        \tend\n\
        end\n\
        \n\
        function _lean_ctx_should_activate\n\
        \tif set -q LEAN_CTX_ACTIVE; or set -q LEAN_CTX_DISABLED; or test (set -q LEAN_CTX_ENABLED; and echo $LEAN_CTX_ENABLED; or echo 1) = '0'\n\
        \t\treturn 1\n\
        \tend\n\
        \tset -l _lc_mode (set -q LEAN_CTX_SHELL_ACTIVATION; and echo $LEAN_CTX_SHELL_ACTIVATION; or echo '{baked_default}')\n\
        \tswitch $_lc_mode\n\
        \t\tcase off none manual\n\
        \t\t\treturn 1\n\
        \t\tcase 'agents-only' agents_only agentsonly\n\
        \t\t\tif _lc_is_agent\n\
        \t\t\t\treturn 0\n\
        \t\t\tend\n\
        \t\t\treturn 1\n\
        \t\tcase '*'\n\
        \t\t\treturn 0\n\
        \tend\n\
        end\n\
        \n\
        if _lean_ctx_should_activate\n\
        \tif command -q lean-ctx\n\
        \t\tlean-ctx-on\n\
        \tend\n\
        end\n"
    )
}

pub fn init_fish(binary: &str) {
    let config = dirs::home_dir()
        .map(|h| h.join(".config/fish/config.fish"))
        .unwrap_or_default();

    let hook_content = generate_hook_fish(binary);

    if write_hook_file("shell-hook.fish", &hook_content).is_some() {
        upsert_source_line(&config, &source_line_fish());
        qprintln!("  Binary: {binary}");
    }
}

pub fn generate_hook_posix(binary: &str) -> String {
    let config = lean_ctx::core::config::Config::load();
    let activation = config.shell_activation_effective();
    let baked_default = match activation {
        lean_ctx::core::config::ShellActivation::Always => "always",
        lean_ctx::core::config::ShellActivation::AgentsOnly => "agents-only",
        lean_ctx::core::config::ShellActivation::Off => "off",
    };
    let alias_list = lean_ctx_ext::rewrite_registry::shell_alias_list();
    format!(
        r#"# lean-ctx shell hook — smart shell mode (track-by-default)
_lean_ctx_cmds=({alias_list})

# Bash expands aliases only in interactive shells. Agent harnesses run their
# Bash tool non-interactively (OpenCode through BASH_ENV), where every alias
# below would be defined but never used (#2092). zsh expands them in both.
if [ -n "${{BASH_VERSION:-}}" ]; then
    shopt -s expand_aliases
fi

# Everything an alias or a user command reaches is named without a leading
# underscore: agent harnesses that snapshot + replay the shell (Claude Code's
# Bash tool) drop `_`-prefixed functions but keep the aliases calling them,
# which failed every aliased command with `_lc: command not found` (#1898).
lean_ctx_is_agent() {{
    [ -n "${{LEAN_CTX_AGENT:-}}" ] || [ -n "${{CURSOR_AGENT:-}}" ] || [ -n "${{CODEX_CLI_SESSION:-}}" ] || [ -n "${{CLAUDECODE:-}}" ] || [ -n "${{CODEBUDDY:-}}" ] || [ -n "${{GEMINI_SESSION:-}}" ]
}}

lean_ctx_notice() {{
    [ -n "${{LEAN_CTX_DEBUG:-}}" ] && [ -t 1 ] && echo "$@"
}}

# lean-ctx exits 126 for a command it blocked and passes on the 126/127 of a
# command that ran. Neither may run (again) raw: the raw fallback is only for a
# lean-ctx that cannot start at all, which `--version` tells apart.
lean_ctx_track() {{
    if [ -n "${{LEAN_CTX_DISABLED:-}}" ] || [ -n "${{LEAN_CTX_NO_HOOK:-}}" ]; then
        command "$@"
        return
    fi
    if [ ! -t 1 ] && ! lean_ctx_is_agent; then
        command "$@"
        return
    fi
    '{binary}' -t "$@"
    local _lc_rc=$?
    if [ "$_lc_rc" -eq 127 ] || [ "$_lc_rc" -eq 126 ]; then
        '{binary}' --version </dev/null >/dev/null 2>&1
        case $? in 126 | 127)
            command "$@"
            return
            ;;
        esac
    fi
    return "$_lc_rc"
}}

lean_ctx_compress() {{
    if [ -n "${{LEAN_CTX_DISABLED:-}}" ] || [ -n "${{LEAN_CTX_NO_HOOK:-}}" ]; then
        command "$@"
        return
    fi
    if [ ! -t 1 ] && ! lean_ctx_is_agent; then
        command "$@"
        return
    fi
    '{binary}' -c "$@"
    local _lc_rc=$?
    if [ "$_lc_rc" -eq 127 ] || [ "$_lc_rc" -eq 126 ]; then
        '{binary}' --version </dev/null >/dev/null 2>&1
        case $? in 126 | 127)
            command "$@"
            return
            ;;
        esac
    fi
    return "$_lc_rc"
}}

# Pre-#1898 names, kept for aliases defined by an older hook in a live shell.
_lc_is_agent() {{ lean_ctx_is_agent; }}
_lc() {{ lean_ctx_track "$@"; }}
_lc_compress() {{ lean_ctx_compress "$@"; }}

lean-ctx-on() {{
    for _lc_cmd in "${{_lean_ctx_cmds[@]}}"; do
        # shellcheck disable=SC2139
        alias "$_lc_cmd"='lean_ctx_track '"$_lc_cmd"
    done
    alias k='lean_ctx_track kubectl'
    export LEAN_CTX_ENABLED=1
    lean_ctx_notice "lean-ctx: ON (track mode — output unchanged, token savings recorded)"
}}

lean-ctx-off() {{
    for _lc_cmd in "${{_lean_ctx_cmds[@]}}"; do
        unalias "$_lc_cmd" 2>/dev/null || true
    done
    unalias k 2>/dev/null || true
    export LEAN_CTX_ENABLED=0
    lean_ctx_notice "lean-ctx: OFF"
}}

lean-ctx-mode() {{
    case "${{1:-}}" in
        compress)
            for _lc_cmd in "${{_lean_ctx_cmds[@]}}"; do
                # shellcheck disable=SC2139
                alias "$_lc_cmd"='lean_ctx_compress '"$_lc_cmd"
            done
            alias k='lean_ctx_compress kubectl'
            export LEAN_CTX_ENABLED=1
            lean_ctx_notice "lean-ctx: COMPRESS mode (all output compressed)"
            ;;
        track)
            lean-ctx-on
            ;;
        off)
            lean-ctx-off
            ;;
        *)
            echo "Usage: lean-ctx-mode <track|compress|off>"
            echo "  track    — Full output, stats recorded (default)"
            echo "  compress — Compressed output for all commands"
            echo "  off      — No aliases, raw shell"
            ;;
    esac
}}

lean-ctx-raw() {{
    LEAN_CTX_RAW=1 command "$@"
}}

# Exit status 0 = ON, 1 = OFF/DISABLED. lean-ctx-off exports
# LEAN_CTX_ENABLED=0, so a set-but-zero value is OFF, not ON (#1971).
# Called on purpose, so it answers on a pipe too: an agent harness captures
# stdout, and a silent status could not be told from a missing hook (#2092).
lean-ctx-status() {{
    if [ -n "${{LEAN_CTX_DISABLED:-}}" ]; then
        echo "lean-ctx: DISABLED (LEAN_CTX_DISABLED is set)"
        return 1
    elif [ "${{LEAN_CTX_ENABLED:-0}}" != "0" ]; then
        echo "lean-ctx: ON"
        return 0
    else
        echo "lean-ctx: OFF"
        return 1
    fi
}}

if [ -n "${{ZSH_VERSION:-}}" ]; then
    _lean-ctx() {{
        local -a completions
        local IFS=$'\n'
        completions=(${{(f)$(lean-ctx __complete zsh -- "${{words[@]:1}}")}})
        if (( ${{#completions}} )); then
            _describe -t commands 'lean-ctx' completions
        fi
    }}
    _lean_ctx_passthrough() {{
        shift words
        (( CURRENT-- ))
        _normal
    }}
    compdef _lean-ctx lean-ctx 2>/dev/null
    compdef _lean-ctx lctx 2>/dev/null
    compdef _lean_ctx_passthrough lean_ctx_track 2>/dev/null
    compdef _lean_ctx_passthrough lean_ctx_compress 2>/dev/null
    compdef _lean_ctx_passthrough _lc 2>/dev/null
    compdef _lean_ctx_passthrough _lc_compress 2>/dev/null
fi

_lean_ctx_should_activate() {{
    [ -z "${{LEAN_CTX_ACTIVE:-}}" ] && [ -z "${{LEAN_CTX_DISABLED:-}}" ] && [ "${{LEAN_CTX_ENABLED:-1}}" != "0" ] || return 1
    case "${{LEAN_CTX_SHELL_ACTIVATION:-{baked_default}}}" in
        off|none|manual) return 1 ;;
        agents-only|agents_only|agentsonly)
            lean_ctx_is_agent ;;
        *) return 0 ;;
    esac
}}

if _lean_ctx_should_activate; then
    command -v lean-ctx >/dev/null 2>&1 && lean-ctx-on
fi
"#
    )
}

pub fn init_posix(is_zsh: bool, binary: &str) {
    let rc_file = if is_zsh {
        dirs::home_dir()
            .map(|h| h.join(".zshrc"))
            .unwrap_or_default()
    } else {
        dirs::home_dir()
            .map(|h| h.join(".bashrc"))
            .unwrap_or_default()
    };

    let shell_ext = if is_zsh { "zsh" } else { "bash" };
    let hook_content = generate_hook_posix(binary);

    if let Some(hook_path) = write_hook_file(&format!("shell-hook.{shell_ext}"), &hook_content) {
        upsert_source_line(&rc_file, &source_line_posix(shell_ext));

        // Bash login shells don't read ~/.bashrc — make sure they pick it up so the hook
        // (and the installer's PATH export) take effect in Terminal.app / IDE login shells.
        if !is_zsh {
            ensure_bash_login_sources_bashrc();
        }

        qprintln!("  Binary: {binary}");

        write_env_sh_for_containers(&hook_content);
        write_lc_path_shims(binary);
        print_docker_env_hints(is_zsh);

        let _ = hook_path;
    }
}

/// Bash login shells (macOS Terminal.app, many IDE terminals, `bash -l`) read
/// `~/.bash_profile` (or `~/.bash_login` / `~/.profile`) and never `~/.bashrc`. Because we
/// install the hook — and the installer adds `~/.local/bin` to PATH — into `~/.bashrc`, a login
/// shell would otherwise see neither. Ensure the login profile sources `~/.bashrc`, exactly as
/// the Debian/Ubuntu default `.profile` does. Idempotent; zsh is unaffected (it always reads
/// `~/.zshrc`), so this is only wired in for bash.
fn ensure_bash_login_sources_bashrc() {
    let Some(home) = dirs::home_dir() else {
        return;
    };

    // Bash reads only the FIRST existing of these on login; target that one, else create
    // ~/.bash_profile. (~/.bashrc is never a login file, so it's not a candidate.)
    let target = [".bash_profile", ".bash_login", ".profile"]
        .iter()
        .map(|f| home.join(f))
        .find(|p| p.exists())
        .unwrap_or_else(|| home.join(".bash_profile"));

    // Already sourcing ~/.bashrc (our snippet or the user's own)? Nothing to do.
    let base = match lean_ctx::config_io::read_existing_config(&target) {
        Ok(base) => base,
        Err(e) => {
            eprintln!("lean-ctx: could not update {}: {e}", target.display());
            return;
        }
    };
    let existing = base.as_deref().unwrap_or_default();
    if existing
        .lines()
        .any(|l| !l.trim_start().starts_with('#') && l.contains(".bashrc"))
    {
        return;
    }

    let snippet = "\n# lean-ctx: load ~/.bashrc in login shells (e.g. macOS Terminal) — begin\n\
         if [ -f \"$HOME/.bashrc\" ]; then . \"$HOME/.bashrc\"; fi\n\
         # lean-ctx: load ~/.bashrc in login shells (e.g. macOS Terminal) — end\n";

    match write_shell_config(&target, base.as_deref(), &format!("{existing}{snippet}")) {
        Ok(()) => qprintln!("  Login shell: {} now sources ~/.bashrc", target.display()),
        Err(e) => eprintln!("lean-ctx: could not update {}: {e}", target.display()),
    }
}

pub fn write_env_sh_for_containers(aliases: &str) {
    // env.sh is a config artifact (sourced via BASH_ENV/CLAUDE_ENV_FILE) → config_dir (#408).
    let env_sh = match lean_ctx::core::paths::config_dir() {
        Ok(d) => d.join("env.sh"),
        Err(_) => return,
    };
    if let Some(parent) = env_sh.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let sanitized_aliases = lean_ctx::core::sanitize::neutralize_shell_content(aliases);
    let mut content = String::from(
        r#"# lean-ctx: passthrough stubs for non-interactive subshells (fixes #255).
# These ensure _lc/_lc_compress exist so inherited aliases don't break.
# The full hook definitions override these when the interactive shell loads.
_lc()          { command "$@"; }
_lc_compress() { command "$@"; }

"#,
    );
    content.push_str(&sanitized_aliases);
    content.push_str(
        r#"

# lean-ctx docker self-heal: re-inject Claude MCP config if Claude overwrote ~/.claude.json
# Guards: container-only + no recursion + no re-entry via BASH_ENV + 60s cooldown + PID-lock
if [ -f /.dockerenv ] || grep -qsE '/docker/|/lxc/' /proc/1/cgroup 2>/dev/null; then
  if [ -z "${LEAN_CTX_ACTIVE:-}" ] && [ -z "${_LEAN_CTX_HEAL:-}" ]; then
    # XDG-only paths (GL #623): never touch ~/.lean-ctx, which would re-collapse
    # a committed XDG layout. heal_ts is STATE, locks live in the DATA dir
    # (where the retired process slot locks lived).
    _LEAN_CTX_STATE_DIR="${XDG_STATE_HOME:-$HOME/.local/state}/lean-ctx"
    _LEAN_CTX_HEAL_TS="${_LEAN_CTX_STATE_DIR}/.heal_ts"
    _LEAN_CTX_HEAL_COOLDOWN=60
    _lean_ctx_heal_needed=1
    if [ -f "$_LEAN_CTX_HEAL_TS" ]; then
      _last_heal=$(cat "$_LEAN_CTX_HEAL_TS" 2>/dev/null || echo 0)
      _now=$(date +%s 2>/dev/null || echo 0)
      if [ $(( _now - _last_heal )) -lt $_LEAN_CTX_HEAL_COOLDOWN ]; then
        _lean_ctx_heal_needed=0
      fi
    fi
    _lean_ctx_lock_count=0
    for _lf in "${XDG_DATA_HOME:-$HOME/.local/share}/lean-ctx/locks"/slot-*.lock; do
      [ -f "$_lf" ] && _lean_ctx_lock_count=$(( _lean_ctx_lock_count + 1 ))
    done
    if [ "$_lean_ctx_heal_needed" = "1" ] && [ "$_lean_ctx_lock_count" -lt 4 ]; then
      export _LEAN_CTX_HEAL=1
      if command -v claude >/dev/null 2>&1 && command -v lean-ctx >/dev/null 2>&1; then
        if ! claude mcp list 2>/dev/null | grep -q "lean-ctx"; then
          LEAN_CTX_ACTIVE=1 LEAN_CTX_QUIET=1 lean-ctx init --agent claude >/dev/null 2>&1
          mkdir -p "$_LEAN_CTX_STATE_DIR" 2>/dev/null
          date +%s > "$_LEAN_CTX_HEAL_TS" 2>/dev/null
        fi
      fi
    fi
  fi
fi
"#,
    );
    match std::fs::write(&env_sh, content) {
        Ok(()) => {
            // Keep JSON-mode stdout clean; non-quiet hints go to stderr.
            if !super::quiet_enabled() {
                eprintln!("  env.sh: {}", env_sh.display());
            }
        }
        Err(e) => eprintln!("lean-ctx: could not write {}: {e}", env_sh.display()),
    }
}

fn print_docker_env_hints(is_zsh: bool) {
    if is_zsh || !lean_ctx::shell::is_container() {
        return;
    }
    let env_sh = lean_ctx::core::paths::config_dir().map_or_else(
        |_| "/root/.config/lean-ctx/env.sh".to_string(),
        |d| d.join("env.sh").to_string_lossy().to_string(),
    );

    let has_bash_env = std::env::var("BASH_ENV").is_ok();
    let has_claude_env = std::env::var("CLAUDE_ENV_FILE").is_ok();

    if has_bash_env && has_claude_env {
        return;
    }

    // Plain text into a log or pipe (launch 09.12.2026, W3 finding 8).
    let tty = std::io::IsTerminal::is_terminal(&std::io::stderr());
    let hint = |line: &str| {
        eprintln!(
            "{}",
            lean_ctx::core::theme::plain_unless_tty(line.to_string(), tty)
        );
    };
    hint("");
    hint("  \x1b[33m⚠  Docker detected — environment hints:\x1b[0m");

    if !has_bash_env {
        hint("  For generic bash -c usage (non-interactive shells):");
        hint(&format!("    \x1b[1mENV BASH_ENV=\"{env_sh}\"\x1b[0m"));
    }
    if !has_claude_env {
        hint("  For Claude Code (sources before each command):");
        hint(&format!(
            "    \x1b[1mENV CLAUDE_ENV_FILE=\"{env_sh}\"\x1b[0m"
        ));
    }
    hint("");
}

pub fn remove_lean_ctx_block(content: &str) -> String {
    const END: &str = "# lean-ctx shell hook — end";
    let content =
        lean_ctx::marked_block::remove_blocks_where(content, is_hook_header, |line| line == END);
    // An end line left alone by a half-deleted block closes nothing.
    let content: String = content
        .split_inclusive('\n')
        .filter(|line| line.trim() != END)
        .collect();
    let content = remove_source_lines(&content);
    if content.lines().any(|line| is_hook_header(line.trim())) {
        return remove_lean_ctx_block_legacy(&content);
    }
    content
}

/// The first line of a hook block, of today's or an older format; not a
/// comment of the user that mentions the hook.
pub(crate) fn is_hook_header(line: &str) -> bool {
    line.strip_prefix("# lean-ctx shell hook")
        .is_some_and(|rest| (rest.is_empty() || rest.starts_with(" — ")) && rest != " — end")
}

/// Removes the lines that load the hook file when a marker line of their block
/// is missing (PowerShell's has no end line): the begin line and the lines
/// `source_line_*` writes below it. An `if` around the hook goes with its
/// `fi`/`end` or, when other lines were added inside, stays complete.
fn remove_source_lines(content: &str) -> String {
    let lines: Vec<&str> = content.split_inclusive('\n').collect();
    let mut out = String::with_capacity(content.len());
    let (mut i, mut in_block) = (0, false);
    // A config directory of the user's choice need not be named `lean-ctx`.
    let here = format!("{}/shell-hook.", resolved_hook_dir_display());
    // On Windows the bash, zsh and fish lines name it as `/c/...`.
    let here_bash = lean_ctx_hooks::hooks::to_bash_compatible_path(&here);
    while i < lines.len() {
        let text = lines[i].trim();
        // Up to 3.4 the header had no end line; the load line follows it.
        let loads = |line: &&str| line.contains("shell-hook.");
        if text == "# lean-ctx shell hook — begin"
            || (is_hook_header(text) && lines.get(i + 1).is_some_and(loads))
        {
            in_block = true;
            i += 1;
            continue;
        }
        let ours = |line: &str| {
            line.contains("lean-ctx/shell-hook.")
                || line.contains("lean-ctx\\shell-hook.")
                || line.contains(&here)
                || line.contains(&here_bash)
                || (in_block && (line.contains("shell-hook.") || line.contains("$leanCtxHook")))
        };
        if !ours(text) {
            in_block = false;
            out.push_str(lines[i]);
            i += 1;
            continue;
        }
        let mut next = i + 1;
        let one_line = text.ends_with('}') || text.ends_with("fi") || text.ends_with("end");
        if text.starts_with("if ") && !one_line {
            while lines.get(next).is_some_and(|line| ours(line)) {
                next += 1;
            }
            if lines
                .get(next)
                .is_some_and(|line| matches!(line.trim(), "fi" | "end"))
            {
                next += 1;
            } else {
                lines[i..next].iter().for_each(|line| out.push_str(line));
            }
        }
        i = next;
    }
    out
}

fn remove_lean_ctx_block_legacy(content: &str) -> String {
    // PowerShell's old block is a nest of functions, closed by its brace.
    if content.contains("if (-not $env:LEAN_CTX_ACTIVE") {
        return remove_lean_ctx_block_ps(content);
    }
    let mut result = String::new();
    let (mut in_block, mut open_if) = (false, false);

    for line in content.lines() {
        if is_hook_header(line.trim()) {
            (in_block, open_if) = (true, false);
            continue;
        }
        if in_block {
            if line.trim().is_empty() {
                continue;
            }
            if open_if && matches!(line.trim(), "fi" | "end") {
                in_block = false;
                continue;
            }
            if !open_if && line.starts_with("if ") && line.contains("LEAN_CTX_") {
                open_if = true;
                continue;
            }
            let alias = line.starts_with("alias ");
            if (alias && (line.contains("lean-ctx") || line.contains("_lc")))
                || line.starts_with('\t')
            {
                continue;
            }
            // An alias of the user among ours stays; anything else ends the block.
            in_block = alias;
            result.push_str(line);
            result.push('\n');
            continue;
        }
        result.push_str(line);
        result.push('\n');
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_remove_lean_ctx_block_posix() {
        let input = r#"# existing config
export PATH="$HOME/bin:$PATH"

# lean-ctx shell hook — transparent CLI compression (95+ patterns)
if [ -z "$LEAN_CTX_ACTIVE" ]; then
alias git='lean-ctx -c git'
alias npm='lean-ctx -c npm'
fi

# other stuff
export EDITOR=vim
"#;
        let result = remove_lean_ctx_block(input);
        assert!(!result.contains("lean-ctx"), "block should be removed");
        assert!(result.contains("export PATH"), "other content preserved");
        assert!(
            result.contains("export EDITOR"),
            "trailing content preserved"
        );
    }

    /// A block without its end line took everything down to the next block's
    /// end with it, or left a lone `fi` that breaks the shell's startup.
    #[test]
    fn an_unfinished_source_block_goes_without_the_users_lines() {
        let user = "alias ll='ls -l'\nif [ -f ~/.x ]; then\n  . ~/.x\nfi\n";
        let block = source_line_posix("zsh");
        assert_eq!(
            remove_lean_ctx_block(&format!("a\n# lean-ctx shell hook — end\n{user}")),
            format!("a\n{user}")
        );
        // The begin line is gone; the block goes whole or not at all.
        for block in [source_line_posix("zsh"), source_line_fish()] {
            let half = block.replace("# lean-ctx shell hook — begin\n", "");
            assert_eq!(remove_lean_ctx_block(&format!("a\n{half}b\n")), "a\nb\n");
        }
        let edited = source_line_posix("zsh")
            .replace("# lean-ctx shell hook — end\n", "")
            .replace("\nfi\n", "\nexport MINE=1\nfi\n");
        assert_eq!(
            remove_lean_ctx_block(&edited),
            edited.replace("# lean-ctx shell hook — begin\n", "")
        );
        let old = "# lean-ctx shell hook — transparent CLI compression (95+ patterns)\n\
                   if [ -z \"$LEAN_CTX_ACTIVE\" ]; then\nalias git='lean-ctx -c git'\n";
        assert_eq!(remove_lean_ctx_block(&format!("{old}fi\n{user}")), user);
        assert_eq!(remove_lean_ctx_block(&format!("{old}{user}")), user);
        // Up to 3.4: a bare header and the load line, no end line.
        let load =
            "[ -f \"$HOME/.lean-ctx/shell-hook.zsh\" ] && . \"$HOME/.lean-ctx/shell-hook.zsh\"";
        let mine = "\nalias gs='lean-ctx -c git status'\n\
                    if [ -z \"$LEAN_CTX_DISABLED\" ]; then\n  export X=1\nfi\n";
        assert_eq!(
            remove_lean_ctx_block(&format!("# lean-ctx shell hook\n{load}\n{mine}")),
            mine
        );
        let mention = format!("# append to lean-ctx shell hook\n{user}");
        assert_eq!(remove_lean_ctx_block(&format!("{block}{mention}")), mention);
        for block in [source_line_posix("zsh"), source_line_fish()] {
            let half = block.replace("# lean-ctx shell hook — end\n", "");
            for tail in ["", block.as_str()] {
                let rc = format!("a\n{half}export MINE=1\n{tail}b\n");
                assert_eq!(remove_lean_ctx_block(&rc), "a\nexport MINE=1\nb\n");
            }
        }
        let profile = format!("a\n{}b\n", source_line_powershell());
        assert_eq!(remove_lean_ctx_block(&profile), "a\nb\n");
    }

    #[test]
    fn test_remove_lean_ctx_block_fish() {
        let input = "# other fish config\nset -x FOO bar\n\n# lean-ctx shell hook — transparent CLI compression (95+ patterns)\nif not set -q LEAN_CTX_ACTIVE\n\talias git 'lean-ctx -c git'\n\talias npm 'lean-ctx -c npm'\nend\n\n# more config\nset -x BAZ qux\n";
        let result = remove_lean_ctx_block(input);
        assert!(!result.contains("lean-ctx"), "block should be removed");
        assert!(result.contains("set -x FOO"), "other content preserved");
        assert!(result.contains("set -x BAZ"), "trailing content preserved");
    }

    #[test]
    fn test_remove_lean_ctx_block_ps() {
        let input = "# PowerShell profile\n$env:FOO = 'bar'\n\n# lean-ctx shell hook — transparent CLI compression (95+ patterns)\nif (-not $env:LEAN_CTX_ACTIVE) {\n  $LeanCtxBin = \"C:\\\\bin\\\\lean-ctx.exe\"\n  function git { & $LeanCtxBin -c \"git $($args -join ' ')\" }\n}\n\n# other stuff\n$env:EDITOR = 'vim'\n";
        let result = remove_lean_ctx_block(input);
        assert!(
            !result.contains("lean-ctx shell hook"),
            "block should be removed"
        );
        assert!(result.contains("$env:FOO"), "other content preserved");
        assert!(result.contains("$env:EDITOR"), "trailing content preserved");
    }

    #[test]
    fn test_remove_lean_ctx_block_ps_nested() {
        let input = "# PowerShell profile\n$env:FOO = 'bar'\n\n# lean-ctx shell hook — transparent CLI compression (95+ patterns)\nif (-not $env:LEAN_CTX_ACTIVE) {\n  $LeanCtxBin = \"lean-ctx\"\n  function _lc {\n    & $LeanCtxBin -c \"$($args -join ' ')\"\n  }\n  if (Get-Command lean-ctx -ErrorAction SilentlyContinue) {\n    function git { _lc git @args }\n    foreach ($c in @('npm','pnpm')) {\n      if ($a) {\n        Set-Variable -Name \"_lc_$c\" -Value $a.Source -Scope Script\n      }\n    }\n  }\n}\n\n# other stuff\n$env:EDITOR = 'vim'\n";
        let result = remove_lean_ctx_block(input);
        let later = input.replace(
            "if (-not $env:LEAN_CTX_ACTIVE) {",
            "if (-not $env:LEAN_CTX_ACTIVE -and -not $env:LEAN_CTX_DISABLED) {",
        );
        assert_eq!(remove_lean_ctx_block(&later), result);
        assert!(
            !result.contains("lean-ctx shell hook"),
            "block should be removed"
        );
        assert!(!result.contains("_lc"), "function should be removed");
        assert!(result.contains("$env:FOO"), "other content preserved");
        assert!(result.contains("$env:EDITOR"), "trailing content preserved");
    }

    #[test]
    fn test_remove_block_no_lean_ctx() {
        let input = "# normal bashrc\nexport PATH=\"$HOME/bin:$PATH\"\n";
        let result = remove_lean_ctx_block(input);
        assert!(result.contains("export PATH"), "content unchanged");
    }

    #[test]
    fn test_bash_hook_contains_pipe_guard_and_agent_bypass() {
        let output = generate_hook_posix("/usr/local/bin/lean-ctx");
        assert!(
            output.contains("! -t 1"),
            "bash/zsh hook must contain pipe guard [ ! -t 1 ]"
        );
        assert!(
            output.contains("lean_ctx_is_agent"),
            "bash/zsh hook must have agent-aware bypass"
        );
        assert!(
            output.contains("CODEX_CLI_SESSION"),
            "agent check must include CODEX_CLI_SESSION"
        );
    }

    #[test]
    fn test_lc_uses_track_mode_by_default() {
        let output = generate_hook_posix("/usr/local/bin/lean-ctx");
        assert!(
            output.contains("'/usr/local/bin/lean-ctx' -t \"$@\""),
            "lean_ctx_track must use -t (track mode)"
        );
        assert!(
            output.contains("'/usr/local/bin/lean-ctx' -c \"$@\""),
            "lean_ctx_compress must use -c (compress mode)"
        );
        assert!(output.contains("alias \"$_lc_cmd\"='lean_ctx_track '\"$_lc_cmd\""));
        assert!(output.contains("alias \"$_lc_cmd\"='lean_ctx_compress '\"$_lc_cmd\""));
    }

    /// #1898: agent harnesses (Claude Code's Bash tool) snapshot the shell and
    /// replay aliases plus only the functions whose names do not start with `_`.
    /// Every alias target — and every function those call — must survive that.
    #[test]
    fn posix_hook_alias_targets_survive_underscore_function_stripping() {
        let output = generate_hook_posix("/usr/local/bin/lean-ctx");
        for line in output.lines().map(str::trim) {
            if let Some(rest) = line.strip_prefix("alias ") {
                let target = rest.split_once('=').map_or("", |(_, t)| t);
                let target = target.trim_start_matches(['\'', '"']);
                assert!(
                    !target.starts_with('_'),
                    "alias must not target an underscore function: {line}"
                );
            }
        }
        for kept in ["lean_ctx_track", "lean_ctx_compress", "lean-ctx-on"] {
            let start = output
                .find(&format!("\n{kept}() {{"))
                .unwrap_or_else(|| panic!("{kept} must be defined"));
            let body = &output[start..start + output[start..].find("\n}\n").unwrap()];
            for called in ["_lc ", "_lc_is_agent", "_lean_ctx_notice", "_lc_compress "] {
                assert!(
                    !body.contains(called),
                    "{kept} must not call stripped function {called}"
                );
            }
        }
    }

    /// End-to-end replay of #1898 in a real bash: source the hook, drop every
    /// `_`-prefixed function exactly like a Claude Code shell snapshot does,
    /// then run an aliased command. Before the fix this printed
    /// `_lc: command not found`.
    #[cfg(unix)]
    #[test]
    fn posix_hook_aliases_work_after_snapshot_style_replay() {
        use std::os::unix::fs::PermissionsExt;
        if std::process::Command::new("bash")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("lean-ctx");
        std::fs::write(&bin, "#!/bin/sh\necho \"lean-ctx:$*\"\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let hook = dir.path().join("hook.sh");
        std::fs::write(&hook, generate_hook_posix(&bin.to_string_lossy())).unwrap();
        let script = dir.path().join("replay.sh");
        std::fs::write(
            &script,
            format!(
                "shopt -s expand_aliases\n\
                 . '{hook}'\n\
                 lean-ctx-on\n\
                 for f in $(compgen -A function); do\n\
                 case \"$f\" in _*) unset -f \"$f\" ;; esac\n\
                 done\n\
                 git status --short\n",
                hook = hook.display()
            ),
        )
        .unwrap();
        let out = std::process::Command::new("bash")
            .arg(&script)
            .env("LEAN_CTX_AGENT", "1")
            .env_remove("LEAN_CTX_DISABLED")
            .env_remove("LEAN_CTX_ACTIVE")
            .env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !stderr.contains("command not found"),
            "aliased command broke after snapshot replay: {stderr}"
        );
        assert!(
            stdout.contains("lean-ctx:-t git status --short"),
            "alias must route through lean-ctx: stdout={stdout} stderr={stderr}"
        );
    }

    /// #1971: after `lean-ctx-off`, `lean-ctx-status` still said ON, because
    /// it only checked that `LEAN_CTX_ENABLED` was set — and off sets it to 0.
    #[cfg(unix)]
    #[test]
    fn posix_status_reports_off_after_lean_ctx_off() {
        if std::process::Command::new("bash")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let hook = dir.path().join("hook.sh");
        std::fs::write(&hook, generate_hook_posix("lean-ctx")).unwrap();
        let out = std::process::Command::new("bash")
            .arg("-c")
            .arg(format!(
                ". '{}'\n\
                 lean-ctx-on; lean-ctx-status; echo \"on=$?\"\n\
                 lean-ctx-off; lean-ctx-status; echo \"off=$?\"\n",
                hook.display()
            ))
            .env_remove("LEAN_CTX_DISABLED")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("on=0"), "status after on: {stdout}");
        assert!(stdout.contains("off=1"), "status after off: {stdout}");
        // #2092: stdout is a pipe here, as in every agent harness.
        assert!(
            stdout.contains("lean-ctx: ON\non=0") && stdout.contains("lean-ctx: OFF\noff=1"),
            "status must answer on a pipe: {stdout}"
        );
    }

    /// #2092: OpenCode runs its Bash tool as `bash -c` with the hook in
    /// `BASH_ENV` — a non-interactive shell, where bash defines aliases but
    /// never expands them. Every intercepted command ran raw, silently.
    #[cfg(unix)]
    #[test]
    fn posix_hook_intercepts_in_a_non_interactive_bash_env_shell() {
        use std::os::unix::fs::PermissionsExt as _;
        if std::process::Command::new("bash")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        // Isolated from tests that change the process environment or the
        // config while this one generates and runs the hook: the shared
        // env lock, and a child shell that inherits nothing but what the
        // test names.
        let _env = lean_ctx::core::data_dir::test_env_lock();
        assert!(lean_ctx_ext::rewrite_registry::shell_alias_list().contains("git"));
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("lean-ctx");
        std::fs::write(&fake, "#!/bin/sh\necho \"via-lean-ctx $*\"\n").unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let hook = dir.path().join("shell-hook.bash");
        std::fs::write(&hook, generate_hook_posix(&fake.to_string_lossy())).unwrap();
        let path = format!("{}:/usr/local/bin:/usr/bin:/bin", dir.path().display());
        let out = std::process::Command::new("bash")
            .arg("-c")
            .arg("git --version")
            .env_clear()
            .env("HOME", dir.path())
            .env("BASH_ENV", &hook)
            .env("PATH", path)
            .env("LEAN_CTX_AGENT", "1")
            .env("LEAN_CTX_SHELL_ACTIVATION", "always")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("via-lean-ctx -t git --version"),
            "git must route through lean-ctx: stdout={stdout} stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn test_posix_shell_has_lean_ctx_mode() {
        let alias_list = lean_ctx_ext::rewrite_registry::shell_alias_list();
        let aliases = r#"
lean-ctx-mode() {{
    case "${{1:-}}" in
        compress) echo compress ;;
        track) echo track ;;
        off) echo off ;;
    esac
}}
"#
        .to_string();
        assert!(
            aliases.contains("lean-ctx-mode()"),
            "lean-ctx-mode function must exist"
        );
        assert!(
            aliases.contains("compress"),
            "compress mode must be available"
        );
        assert!(aliases.contains("track"), "track mode must be available");
        let _ = alias_list;
    }

    #[test]
    fn test_fish_hook_contains_pipe_guard_and_agent_bypass() {
        let output = generate_hook_fish("/usr/local/bin/lean-ctx");
        assert!(
            output.contains("isatty stdout"),
            "fish hook must contain pipe guard (isatty stdout)"
        );
        assert!(
            output.contains("_lc_is_agent"),
            "fish hook must have agent-aware bypass"
        );
    }

    /// The Windows half of `wrappers_run_raw_only_when_lean_ctx_cannot_start`,
    /// plus the raw helper: runs the hook in a real PowerShell (CI's Windows and
    /// Linux images ship `pwsh`); without one there is nothing to run it in.
    #[test]
    fn powershell_hook_runs_raw_only_when_lean_ctx_cannot_start() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, text: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, text).unwrap();
            path.to_string_lossy().into_owned()
        };
        // Stand-ins for lean-ctx: one starts and blocks (126), one never starts.
        let blocks = write(
            "blocks.ps1",
            "if ($args[0] -eq '--version') { exit 0 }\n\"wrapped raw=$env:LEAN_CTX_RAW $args\"\nexit 126\n",
        );
        let dead = write("dead.ps1", "exit 126\n");
        let run = |binary: &str, command: &str| {
            let hook = generate_hook_powershell(binary);
            assert!(hook.contains("[Console]::IsOutputRedirected"));
            // The test reads stdout through a pipe, where the hook steps aside.
            let hook = hook.replace("[Console]::IsOutputRedirected", "$false");
            let script = write("run.ps1", &format!("{hook}\n{command}\n"));
            let mut pwsh = std::process::Command::new("pwsh");
            pwsh.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", &script])
                .env("LEAN_CTX_SHELL_ACTIVATION", "always")
                .env("POWERSHELL_TELEMETRY_OPTOUT", "1");
            for name in ["ACTIVE", "DISABLED", "NO_HOOK", "RAW"] {
                pwsh.env_remove(format!("LEAN_CTX_{name}"));
            }
            let out = pwsh.output().ok()?;
            Some(String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n"))
        };

        let Some(blocked) = run(&blocks, "_lc git --version; \"rc=$LASTEXITCODE\"") else {
            return;
        };
        assert_eq!(blocked, "wrapped raw= -c git --version\nrc=126\n");
        let started_raw = run(&dead, "_lc git --version; \"rc=$LASTEXITCODE\"").unwrap();
        assert!(
            started_raw.starts_with("git version") && started_raw.ends_with("rc=0\n"),
            "{started_raw}"
        );
        let raw = run(
            &blocks,
            "lean-ctx-raw _lc git --version; \"left=[$env:LEAN_CTX_RAW]\"",
        )
        .unwrap();
        assert_eq!(raw, "wrapped raw=1 -c git --version\nleft=[]\n");
    }

    #[test]
    fn powershell_hook_binary_is_native_not_msys() {
        // #518: PowerShell/pwsh execute the path via the `&` call operator and
        // cannot run an MSYS `/c/...` path — they must get the native binary.
        let win = "C:/Users/Dawid/.cargo/bin/lean-ctx.exe";
        assert_eq!(hook_binary_for_shell("powershell", win), win);
        assert_eq!(hook_binary_for_shell("pwsh", win), win);
        assert!(!hook_binary_for_shell("powershell", win).contains("/c/"));
    }

    #[test]
    fn posix_hook_binary_keeps_msys_form_on_windows_drive() {
        // bash/zsh/fish source the hook from a POSIX shell, so a Windows drive
        // path is converted to the MSYS `/c/...` form for them.
        let win = "C:/Users/Dawid/.cargo/bin/lean-ctx.exe";
        let msys = "/c/Users/Dawid/.cargo/bin/lean-ctx.exe";
        assert_eq!(hook_binary_for_shell("bash", win), msys);
        assert_eq!(hook_binary_for_shell("zsh", win), msys);
        assert_eq!(hook_binary_for_shell("fish", win), msys);
    }

    #[test]
    fn test_remove_lean_ctx_block_new_format_with_end_marker() {
        let input = r#"# existing config
export PATH="$HOME/bin:$PATH"

# lean-ctx shell hook — transparent CLI compression (95+ patterns)
_lean_ctx_cmds=(git npm pnpm)

lean-ctx-on() {
    for _lc_cmd in "${_lean_ctx_cmds[@]}"; do
        alias "$_lc_cmd"='lean-ctx -c '"$_lc_cmd"
    done
    export LEAN_CTX_ENABLED=1
    [ -t 1 ] && echo "lean-ctx: ON"
}

lean-ctx-off() {
    export LEAN_CTX_ENABLED=0
    [ -t 1 ] && echo "lean-ctx: OFF"
}

if [ -z "${LEAN_CTX_ACTIVE:-}" ] && [ "${LEAN_CTX_ENABLED:-1}" != "0" ]; then
    lean-ctx-on
fi
# lean-ctx shell hook — end

# other stuff
export EDITOR=vim
"#;
        let result = remove_lean_ctx_block(input);
        assert!(!result.contains("lean-ctx-on"), "block should be removed");
        assert!(!result.contains("lean-ctx shell hook"), "marker removed");
        assert!(result.contains("export PATH"), "other content preserved");
        assert!(
            result.contains("export EDITOR"),
            "trailing content preserved"
        );
    }

    #[test]
    fn env_sh_for_containers_includes_self_heal() {
        let _g = lean_ctx::core::data_dir::test_env_lock();
        let tmp = tempfile::tempdir().expect("tempdir");
        // env.sh is a config artifact (#408) → written under config_dir().
        let config_dir = tmp.path().join("config");
        std::fs::create_dir_all(&config_dir).expect("mkdir config");
        lean_ctx::test_env::set_var("LEAN_CTX_CONFIG_DIR", &config_dir);

        write_env_sh_for_containers("alias git='lean-ctx -c git'\n");
        let env_sh = config_dir.join("env.sh");
        let content = std::fs::read_to_string(&env_sh).expect("env.sh exists");
        if !cfg!(windows)
            && let Ok(mut bash) = std::process::Command::new("bash")
                .arg("-n")
                .arg(&env_sh)
                .spawn()
        {
            let ok = bash.wait().is_ok_and(|s| s.success());
            assert!(ok, "generated env.sh must be valid bash");
        }
        assert!(
            content.contains(r#"_lc()          { command "$@"; }"#),
            "env.sh must contain _lc passthrough stub for non-interactive shells"
        );
        assert!(
            content.contains(r#"_lc_compress() { command "$@"; }"#),
            "env.sh must contain _lc_compress passthrough stub"
        );
        assert!(content.contains("lean-ctx docker self-heal"));
        assert!(content.contains("claude mcp list"));
        assert!(content.contains("lean-ctx init --agent claude"));
        assert!(
            content.contains("_LEAN_CTX_HEAL"),
            "env.sh must guard against recursive self-heal"
        );
        assert!(
            content.contains("LEAN_CTX_ACTIVE"),
            "env.sh must check LEAN_CTX_ACTIVE to prevent re-entry"
        );
        assert!(
            content.contains("/.dockerenv"),
            "env.sh self-heal must be gated to container environments"
        );
        // GL #623/#627: the self-heal must never create or read ~/.lean-ctx,
        // which would re-collapse a committed XDG layout. heal_ts → XDG state,
        // lock count → XDG data.
        assert!(
            !content.contains("$HOME/.lean-ctx") && !content.contains("${HOME}/.lean-ctx"),
            "self-heal must not touch ~/.lean-ctx (GL #623)"
        );
        assert!(
            content.contains("${XDG_STATE_HOME:-$HOME/.local/state}/lean-ctx"),
            "heal_ts must live under the XDG state dir"
        );
        assert!(
            content.contains("${XDG_DATA_HOME:-$HOME/.local/share}/lean-ctx/locks"),
            "lock count must read the XDG data lock dir"
        );

        lean_ctx::test_env::remove_var("LEAN_CTX_CONFIG_DIR");
    }

    #[cfg(unix)]
    #[test]
    fn bash_login_profile_sources_bashrc_idempotently() {
        let _g = lean_ctx::core::data_dir::test_env_lock();
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path();
        let prev = std::env::var_os("HOME");
        lean_ctx::test_env::set_var("HOME", home);

        std::fs::write(home.join(".bashrc"), "# bashrc\n").expect("write .bashrc");
        // No login profile yet → the function must create ~/.bash_profile.

        ensure_bash_login_sources_bashrc();
        let profile = home.join(".bash_profile");
        let first = std::fs::read_to_string(&profile).expect(".bash_profile created");
        assert!(
            first.contains(". \"$HOME/.bashrc\""),
            "login profile must source ~/.bashrc: {first}"
        );
        let markers = first.matches("load ~/.bashrc in login shells").count();

        // Second run is a no-op: it already sources ~/.bashrc.
        ensure_bash_login_sources_bashrc();
        let second = std::fs::read_to_string(&profile).expect("read profile");
        assert_eq!(
            second.matches("load ~/.bashrc in login shells").count(),
            markers,
            "snippet must not be duplicated on re-run"
        );

        match prev {
            Some(v) => lean_ctx::test_env::set_var("HOME", v),
            None => lean_ctx::test_env::remove_var("HOME"),
        }
    }

    /// An rc file that was not UTF-8 read as empty and was replaced, and the
    /// user's own `.lean-ctx.bak` next to it was overwritten.
    #[cfg(unix)]
    #[test]
    fn rc_edit_keeps_unreadable_files_links_and_foreign_backups() {
        let _iso = lean_ctx::core::data_dir::isolated_data_dir();
        let home = tempfile::tempdir().unwrap();
        let _home = lean_ctx::test_env::EnvVarGuard::set("HOME", home.path().to_str().unwrap());
        let line = source_line_posix("zsh");

        let latin1 = home.path().join(".bashrc");
        std::fs::write(&latin1, b"# f\xfcr mich\n").unwrap();
        upsert_source_line(&latin1, &line);
        assert_eq!(std::fs::read(&latin1).unwrap(), b"# f\xfcr mich\n");

        let dotfile = home.path().join("dotfiles/zshrc");
        std::fs::create_dir_all(dotfile.parent().unwrap()).unwrap();
        std::fs::write(&dotfile, "export A=1\n").unwrap();
        let rc = home.path().join(".zshrc");
        std::os::unix::fs::symlink(&dotfile, &rc).unwrap();
        let theirs = home.path().join(".zshrc.lean-ctx.bak");
        std::fs::write(&theirs, "mine").unwrap();
        upsert_source_line(&rc, &line);
        assert!(rc.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(
            std::fs::read_to_string(&dotfile).unwrap(),
            format!("export A=1\n{line}")
        );
        assert_eq!(std::fs::read_to_string(&theirs).unwrap(), "mine");
    }

    #[test]
    fn test_source_line_posix() {
        let line = source_line_posix("zsh");
        assert!(line.contains("shell-hook.zsh"));
        assert!(line.contains("[ -f"));
    }

    #[test]
    fn test_source_line_fish() {
        let line = source_line_fish();
        assert!(line.contains("shell-hook.fish"));
        assert!(line.contains("source"));
    }

    #[test]
    fn test_source_line_powershell() {
        let line = source_line_powershell();
        assert!(line.contains("shell-hook.ps1"));
        assert!(line.contains("Test-Path"));
    }
}
