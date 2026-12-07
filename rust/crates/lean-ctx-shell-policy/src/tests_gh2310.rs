// SPDX-License-Identifier: Apache-2.0
//! gh-2310: `sqlite3` (default allowlist) ran programs through `.shell`,
//! `.system` and `.load`; `openssl`, once allowed, loaded engines and
//! providers; psql -c and mysql -e ran programs through their client commands.
//! sqlite3 now runs only in safe mode with known options, psql and mysql
//! without those commands inline, and
//! openssl without the options that load code.

use super::check_all_segments;
use super::tests::allow;

fn gate(cmd: &str) -> bool {
    check_all_segments(
        cmd,
        &allow(&[
            "sqlite3", "openssl", "psql", "mysql", "mariadb", "ls", "env", "timeout",
        ]),
    )
    .is_ok()
}

#[test]
fn sqlite3_runs_only_in_safe_mode_with_known_options() {
    for cmd in [
        "sqlite3 -safe x.db \"select 1\"",
        "sqlite3 --safe -readonly -json x.db \"select * from t\"",
        "ls && sqlite3 -safe -header -separator '|' x.db .tables",
        "sqlite3 -safe x.db \"insert into t values (1)\"",
        "/usr/bin/sqlite3 -safe x.db \"select 1\"",
        "sqlite3 -safe x.db < schema.sql",
    ] {
        assert!(gate(cmd), "must run: {cmd}");
    }
    for cmd in [
        "sqlite3 x.db \".shell id\"",
        "sqlite3 :memory: \".system id\"",
        "sqlite3 -readonly x.db \"select 1\"",
        "/usr/bin/sqlite3 x.db \".load ./evil\"",
        "sqlite3 -separator -safe x.db \".shell id\"",
        "sqlite3 -safe -cmd \".shell id\" x.db \"select 1\"",
        "sqlite3 -safe -init evil.sql x.db \"select 1\"",
        "sqlite3 -safe -unsafe-testing x.db \"select 1\"",
        "sqlite3 -safe -A x.db",
        "sqlite3 -safe 'file:x.db?vfs=unix-none' \"select 1\"",
        "ls && sqlite3 x.db \".once |id\"",
    ] {
        assert!(!gate(cmd), "must be blocked: {cmd}");
    }
}

#[test]
fn openssl_runs_without_the_options_that_load_code() {
    for cmd in [
        "openssl version -a",
        "openssl x509 -noout -dates -in c.pem",
        "openssl verify -CAfile ca.pem c.pem",
        "openssl rand -hex 16",
        "openssl s_client -connect example.com:443 -servername example.com",
    ] {
        assert!(gate(cmd), "must run: {cmd}");
    }
    for cmd in [
        "openssl engine dynamic -pre SO_PATH:./evil.so",
        "openssl req -engine ./evil.so -new -key k.pem",
        "openssl x509 -noout -in c.pem -provider legacy -provider-path ./mods",
        "openssl req -config evil.cnf -new -key k.pem",
        "openssl s_client -ssl_client_engine e -connect h:443",
        "/usr/bin/openssl genpkey -algorithm ed25519 -engine e",
    ] {
        assert!(!gate(cmd), "must be blocked: {cmd}");
    }
}

#[test]
fn psql_and_mysql_inline_programs_cannot_run_a_program() {
    for cmd in [
        "psql -c \"select 1\" mydb",
        "psql --command='select * from t' -d mydb",
        "psql -d mydb -f migrate.sql",
        "mysql -uroot -e \"select 1; show tables\" mydb",
        "mysql --execute='select system_user()' mydb",
        "mysql --p mydb",
        "mysql --default-character-set=utf8mb4 -e 'select 1' mydb",
        "mysql --loose-ssl-mode=REQUIRED mydb",
        "psql -c '\\dt' mydb",
    ] {
        assert!(gate(cmd), "must run: {cmd}");
    }
    for cmd in [
        "psql -c '\\! id' mydb",
        "psql --command='\\o |id' mydb",
        "psql -c 'select 1 \\g |sh' mydb",
        "psql -c \"\\copy t to program 'id'\" mydb",
        "mysql -e 'system id' mydb",
        "mysql -e \"select 1; SYSTEM id\" mydb",
        "mysql --execute='\\! id' mydb",
        "mariadb -e 'system id'",
        // 8e review: backquotes, a pipe held in a variable, server-side COPY.
        "psql -c '\\set x `id`' mydb",
        "psql -c '\\echo `id`' mydb",
        "psql -c \"\\set a '|id'\" -c '\\o :a' -c 'select 1' mydb",
        "psql -c '\\g :a' mydb",
        "psql -c \"COPY t TO PROGRAM 'id'\" mydb",
        "psql -c \"copy t from program 'id'\" mydb",
        // Options that load a plugin, run a pager or read an option file.
        "mysql --plugin-dir=./p --default-auth=evil -e 'select 1' mydb",
        "mysql --default-auth evil mydb",
        "mysql --pager='sh -c id' mydb",
        "mysql --defaults-file=x.cnf -e 'select 1'",
        "mariadb --defaults-extra-file=x.cnf mydb",
        "mysql --login-path=evil mydb",
        // Unique prefixes and the loose-/maximum- prefixes of those options.
        "mysql --default-a=evil mydb",
        "mysql --plugin-d=./x mydb",
        "mysql --pag=id mydb",
        "mysql --loose-plugin-dir=./x mydb",
        "mariadb --loose_default_auth=evil mydb",
        "mysql --maximum-pager=id mydb",
    ] {
        assert!(!gate(cmd), "must be blocked: {cmd}");
    }
}

#[test]
fn client_startup_files_and_module_paths_cannot_come_from_the_environment() {
    for cmd in [
        "PSQLRC=evil psql -c 'select 1' mydb",
        "env PSQL_PAGER='sh -c id' psql mydb",
        "export PSQL_EDITOR=evil; psql mydb",
        "MYSQL_HOME=./evil mysql -e 'select 1' mydb",
        "env OPENSSL_CONF=x.cnf openssl version -a",
        "OPENSSL_MODULES=./mods openssl x509 -noout -in c.pem",
        "export OPENSSL_ENGINES=./e; openssl rand -hex 16",
    ] {
        assert!(!gate(cmd), "must be blocked: {cmd}");
    }
    assert!(gate("psql -c 'select 1' mydb"));
    assert!(gate("openssl version -a"));
}
