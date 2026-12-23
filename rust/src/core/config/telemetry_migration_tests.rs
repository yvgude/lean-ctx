// SPDX-License-Identifier: Apache-2.0

use super::Config;

#[test]
fn legacy_contributor_retains_explicit_preference() {
    let migrated =
        Config::migrate_v4_config_document("[cloud]\ncontribute_enabled = true\n", None, false)
            .expect("valid legacy config")
            .expect("legacy flag requires migration");
    let parsed: Config = toml::from_str(&migrated).expect("migrated config parses");
    assert!(!parsed.cloud.contribute_enabled);
    assert!(parsed.telemetry.enabled);
    assert_eq!(
        parsed.telemetry.preference,
        super::TelemetryPreference::ExplicitlyEnabled
    );
}

#[test]
fn legacy_contributor_explicit_opt_out_survives_migration() {
    let migrated = Config::migrate_v4_config_document(
        "[cloud]\ncontribute_enabled = true\n\n[telemetry]\nenabled = false\n",
        None,
        false,
    )
    .expect("valid legacy config")
    .expect("legacy flag requires migration");
    let parsed: Config = toml::from_str(&migrated).expect("migrated config parses");
    assert!(!parsed.cloud.contribute_enabled);
    assert!(!parsed.telemetry.enabled);
}

#[test]
fn telemetry_migration_is_idempotent_after_legacy_flag_is_cleared() {
    let legacy = "[cloud]\ncontribute_enabled = false\n\n[telemetry]\nenabled = false\n";
    // The retired `[cloud]` table is removed once; the opt-out stays.
    let current = Config::migrate_v4_config_document(legacy, None, false)
        .expect("valid legacy config")
        .expect("the retired table is removed");
    assert!(!current.contains("[cloud]"), "{current}");
    let parsed: Config = toml::from_str(&current).expect("migrated config parses");
    assert!(!parsed.telemetry.enabled);
    assert_eq!(
        Config::migrate_v4_config_document(&current, None, false).expect("valid current config"),
        None
    );
}

#[test]
fn malformed_legacy_config_fails_closed_without_rewrite() {
    assert!(
        Config::migrate_v4_config_document("[cloud\n", None, false).is_err(),
        "unparseable user config must not be rewritten"
    );
}

/// Writes `raw` as the user's config before the isolated state dir is used, the
/// way synced dotfiles, a container image or a deleted state dir present it.
fn config_on_fresh_state(raw: &str) -> crate::core::data_dir::IsolatedDataDir {
    let isolated = crate::core::data_dir::isolated_data_dir_with(|dir| {
        std::fs::write(dir.join("config.toml"), raw).expect("config");
    });
    assert_eq!(
        Config::path().expect("isolated config path"),
        isolated.path().join("config.toml")
    );
    isolated
}

fn config_text() -> String {
    std::fs::read_to_string(Config::path().expect("isolated config path")).expect("config on disk")
}

#[test]
fn a_saved_opt_out_survives_the_first_load_on_fresh_state() {
    for raw in [
        "[telemetry]\nenabled = false\n",
        "[telemetry]\nenabled = false\npreference = \"default_on\"\nlast_heartbeat = \"2026-07-01\"\n",
        "[telemetry]\nenabled = false\npreference = \"explicitly_disabled\"\n",
        "[telemetry]\npreference = \"explicitly_disabled\"\n",
    ] {
        let _isolated = config_on_fresh_state(raw);
        // The migration itself, not a config another test left in the cache.
        let mut migrated: Config = toml::from_str(raw).expect("config parses");
        migrated.migrate_v4_config_on_disk();
        for cfg in [migrated, Config::load()] {
            assert!(cfg.telemetry.explicitly_disabled(), "{raw}");
            assert!(!cfg.telemetry.send_eligible(None, None), "{raw}");
            assert_eq!(config_text(), raw, "the opt-out is not rewritten");
        }
        assert!(!crate::core::telemetry_consent::telemetry_would_send());
    }
}

/// Another pending migration rewrites the file; the opt-out must come through.
#[test]
fn a_saved_opt_out_survives_a_migration_that_rewrites_the_config() {
    let _isolated =
        config_on_fresh_state("terse_agent = \"full\"\n\n[telemetry]\nenabled = false\n");
    let mut cfg: Config = toml::from_str(&config_text()).expect("config parses");
    cfg.migrate_v4_config_on_disk();
    assert!(!cfg.telemetry.send_eligible(None, None));
    let text = config_text();
    assert!(text.contains("compression_level"), "{text}");
    let saved: Config = toml::from_str(&text).expect("migrated config parses");
    assert!(!saved.telemetry.enabled, "{text}");
}

#[test]
fn a_legacy_contributor_opt_in_never_overrides_a_saved_opt_out() {
    for opt_out in [
        "enabled = false",
        "enabled = false\npreference = \"default_on\"",
        "preference = \"explicitly_disabled\"",
    ] {
        let raw = format!("[cloud]\ncontribute_enabled = true\n\n[telemetry]\n{opt_out}\n");
        // The document alone decides, also when the loaded value (here: a
        // selected profile) says otherwise.
        let document = Config::migrate_v4_config_document(&raw, None, false)
            .expect("valid legacy config")
            .expect("legacy flag requires migration");
        let parsed: Config = toml::from_str(&document).expect("migrated config parses");
        assert!(parsed.telemetry.explicitly_disabled(), "{document}");

        let _isolated = config_on_fresh_state(&raw);
        let mut cfg: Config = toml::from_str(&config_text()).expect("config parses");
        cfg.migrate_v4_config_on_disk();
        assert!(!cfg.cloud.contribute_enabled);
        assert!(!cfg.telemetry.send_eligible(None, None), "{raw}");
        let text = config_text();
        assert!(!text.contains("contribute_enabled"), "{text}");
        let saved: Config = toml::from_str(&text).expect("migrated config parses");
        assert!(!saved.telemetry.send_eligible(None, None), "{text}");
    }
}
