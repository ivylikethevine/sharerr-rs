#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;

#[test]
fn quiet_hours_parse_print_and_wrap_past_midnight() {
    let day: QuietHours = "01:00-07:30".parse().unwrap();
    assert_eq!(day.to_string(), "01:00-07:30");
    assert!(day.contains(60) && day.contains(449));
    assert!(!day.contains(59) && !day.contains(450));

    let night: QuietHours = "22:00-06:00".parse().unwrap();
    assert!(night.contains(23 * 60) && night.contains(0) && night.contains(359));
    assert!(!night.contains(360) && !night.contains(21 * 60 + 59));

    for bad in [
        "",
        "1:00-7:00",
        "01:00",
        "24:00-01:00",
        // Not `01:60-02:00`: with the minute check off by one, `01:60`
        // reads as 02:00 and the same-minute rule would reject it instead.
        "01:60-03:00",
        "03:00-03:00",
        "aa:bb-cc:dd",
    ] {
        assert!(bad.parse::<QuietHours>().is_err(), "{bad:?}");
    }
}

#[test]
fn the_quiet_cap_needs_a_window_a_quiet_cap_and_a_normal_cap() {
    let full = SeedingConfig {
        upload_limit_kib: Some(100),
        quiet_hours: Some("01:00-07:00".parse().unwrap()),
        quiet_upload_limit_kib: Some(10),
        ..SeedingConfig::default()
    };
    assert_eq!(full.upload_limit_at(120), Some(10));
    assert_eq!(full.upload_limit_at(8 * 60), Some(100));
    let no_normal = SeedingConfig {
        upload_limit_kib: None,
        ..full
    };
    assert_eq!(
        no_normal.upload_limit_at(120),
        None,
        "nothing to go back to"
    );
    let no_quiet_cap = SeedingConfig {
        quiet_upload_limit_kib: None,
        ..full
    };
    assert_eq!(no_quiet_cap.upload_limit_at(120), Some(100));
}

#[test]
fn quiet_hours_round_trip_through_toml() {
    let config: Config = toml_edit::de::from_str(
        "[seeding]\nupload_limit_kib = 100\nquiet_hours = \"23:30-06:00\"\nquiet_upload_limit_kib = 5\n",
    )
    .unwrap();
    assert_eq!(
        config.seeding.quiet_hours.unwrap().to_string(),
        "23:30-06:00"
    );
    assert!(toml_edit::de::from_str::<Config>("[seeding]\nquiet_hours = \"soon\"\n").is_err());
}

/// Every writable path must name a field that actually exists on `Config`.
///
/// The same dotted strings are typed by hand in the settings handlers and
/// again in `settings.html`, and generated a third time from `SHARERR_*`
/// environment variables — a typo in any one compiles cleanly and simply
/// stops matching, leaving a field that looks editable while the environment
/// has it pinned.
///
/// Walking the serialised form rather than naming fields again keeps this
/// honest: renaming a field in `Config` breaks this test rather than silently
/// making a constant wrong.
#[test]
fn every_writable_path_resolves_to_a_real_config_field() {
    // Every *arr app is `None` by default and would serialise to null, so
    // populate them all — the paths under them are the point, and a newly added
    // app that nobody populated here would be silently unverified.
    let service = |url: &str| {
        Some(ServiceConfig {
            url: Url::parse(url).unwrap(),
        })
    };
    let config = Config {
        sonarr: service("http://sonarr:8989"),
        radarr: service("http://radarr:7878"),
        lidarr: service("http://lidarr:8686"),
        readarr: service("http://readarr:8787"),
        whisparr: service("http://whisparr:6969"),
        ..Config::default()
    };
    let document = serde_json::to_value(&config).unwrap();

    for path in config_paths::ALL {
        let mut cursor = &document;
        for segment in path.split('.') {
            cursor = cursor.get(segment).unwrap_or_else(|| {
                panic!("config path {path:?} has no field {segment:?} on Config")
            });
        }
    }
}

/// `Config::service` keeps its own match rather than joining
/// `ARR_WIRING` — it returns a field reference, which a `(source, &str,
/// &str)` row cannot express — so nothing but this test would catch a
/// sixth app added to the table and forgotten in that match.
#[test]
fn service_resolves_every_source_arr_wiring_lists() {
    let populated = |url: &str| {
        Some(ServiceConfig {
            url: Url::parse(url).unwrap(),
        })
    };
    let config = Config {
        sonarr: populated("http://sonarr:8989"),
        radarr: populated("http://radarr:7878"),
        lidarr: populated("http://lidarr:8686"),
        readarr: populated("http://readarr:8787"),
        whisparr: populated("http://whisparr:6969"),
        ..Config::default()
    };

    for (source, ..) in ARR_WIRING {
        assert!(
            config.service(*source).is_some(),
            "{source:?} is in ARR_WIRING but Config::service has no arm for it"
        );
    }
    assert!(
        config.service(crate::MediaSource::Directory).is_none(),
        "Directory has no service section and must not gain one"
    );
}

/// The reachability probe dials this instance's own public address from
/// inside its own network, which NAT hairpinning breaks on plenty of
/// working setups — so it has to stay off unless an operator asks for it,
/// or a healthy instance reports a scary failure nobody went looking for.
#[test]
fn the_reachability_check_is_off_by_default() {
    assert!(!Config::default().checks.reachability);
}

/// These three fields replaced hardcoded constants
/// (`gossip::EXCHANGE_INTERVAL`, `lighthouse_client::INTERVAL`,
/// `lighthouse_client::QUIET_THRESHOLD_SECS`) — the default has to match
/// the old literal exactly, or every existing deployment's gossip and
/// lighthouse cadence changes the moment it upgrades.
#[test]
fn gossip_and_lighthouse_intervals_default_to_their_old_hardcoded_values() {
    let config = Config::default();
    assert_eq!(config.gossip.exchange_secs, 900);
    assert_eq!(config.lighthouse.interval_secs, 900);
    assert_eq!(config.lighthouse.quiet_secs, 3600);
}

/// No settings-page field reaches these (see [`GossipConfig`]'s own
/// doc for why), but `sharerr.toml` and a `SHARERR_*` override both
/// still have to work — this is how a tier-3 test bed of several real
/// sharerr nodes converges in seconds rather than the production
/// default's fifteen minutes.
#[test]
fn gossip_and_lighthouse_intervals_are_overridable_from_toml() {
    let config: Config = toml_edit::de::from_str(
        "[gossip]\nexchange_secs = 3\n\n[lighthouse]\ninterval_secs = 3\nquiet_secs = 5\n",
    )
    .unwrap();
    assert_eq!(config.gossip.exchange_secs, 3);
    assert_eq!(config.lighthouse.interval_secs, 3);
    assert_eq!(config.lighthouse.quiet_secs, 5);
}

/// The environment scan lowercases `SHARERR_*` and turns `__` into `.`, so a
/// path containing an uppercase letter could never be matched by an override
/// and would render as editable no matter what the operator set.
#[test]
fn writable_paths_are_lowercase_so_env_overrides_can_match_them() {
    for path in config_paths::ALL {
        assert_eq!(
            **path,
            *path.to_lowercase(),
            "{path:?} must be lowercase to match a SHARERR_* override"
        );
    }
}

/// `torrent_client_for` must resolve each backend's own settings
/// regardless of which one `torrent_backend` currently selects — the
/// settings page's "Test connection" button for the *other* client
/// depends on this: an operator filling in Transmission's fields while
/// qBittorrent is still active must be able to test what they just typed.
/// `TransmissionConfig::login` and `RtorrentConfig::login` are `username`
/// on disk: the Rust identifier moved (see the field docs for why), and
/// the TOML key must not, or every existing `sharerr.toml` and
/// `SHARERR_*__USERNAME` override silently stops applying.
#[test]
fn the_client_login_fields_keep_username_as_their_toml_key() {
    let config: Config = toml_edit::de::from_str(
        "[transmission]\nusername = \"sam\"\n\n[rtorrent]\nusername = \"alex\"\n",
    )
    .unwrap();
    assert_eq!(config.transmission.login, "sam");
    assert_eq!(config.rtorrent.login, "alex");

    let out = toml_edit::ser::to_string_pretty(&config).unwrap();
    assert!(out.contains("username = \"sam\""), "{out}");
    assert!(out.contains("username = \"alex\""), "{out}");
    assert!(!out.contains("login"), "{out}");
}

#[test]
fn torrent_client_for_ignores_the_currently_selected_backend() {
    let config = Config {
        torrent_backend: TorrentBackend::Qbittorrent,
        qbittorrent: QbitConfig {
            url: Url::parse("http://qbit.example:8080").unwrap(),
            ..QbitConfig::default()
        },
        transmission: TransmissionConfig {
            url: Url::parse("http://trans.example:9091").unwrap(),
            login: "sam".to_owned(),
            ..TransmissionConfig::default()
        },
        rtorrent: RtorrentConfig {
            url: Url::parse("http://seedbox.example/RPC2").unwrap(),
            login: "alex".to_owned(),
            ..RtorrentConfig::default()
        },
        ..Config::default()
    };

    let qbit = config.torrent_client_for(TorrentBackend::Qbittorrent);
    assert_eq!(qbit.url.as_str(), "http://qbit.example:8080/");
    assert_eq!(
        qbit.primary_credential,
        Some(secret_keys::QBITTORRENT_API_KEY)
    );

    let transmission = config.torrent_client_for(TorrentBackend::Transmission);
    assert_eq!(transmission.url.as_str(), "http://trans.example:9091/");
    assert_eq!(transmission.login, Some("sam"));
    assert_eq!(
        transmission.fallback_credential,
        Some(secret_keys::TRANSMISSION_PASSWORD)
    );

    let rtorrent = config.torrent_client_for(TorrentBackend::Rtorrent);
    // No trailing slash appended, unlike qBittorrent/Transmission above —
    // this is the exact RPC endpoint, not a base to join a path onto.
    assert_eq!(rtorrent.url.as_str(), "http://seedbox.example/RPC2");
    assert_eq!(rtorrent.login, Some("alex"));
    assert_eq!(rtorrent.primary_credential, None);
    assert_eq!(
        rtorrent.fallback_credential,
        Some(secret_keys::RTORRENT_PASSWORD)
    );
    assert!(
        !rtorrent.skip_checking,
        "rTorrent cannot skip its hash check"
    );

    // `torrent_client()` is the same resolution, applied to whichever
    // backend is actually selected.
    assert_eq!(config.torrent_client().url, qbit.url);
}

/// `library` entries round-trip through serde, and a kind outside the four
/// known ones is a startup error rather than a silently empty library.
#[test]
fn library_sections_round_trip_and_reject_unknown_kinds() {
    let config: Config = serde_json::from_value(serde_json::json!({
        "library": [
            { "path": "/media/extras", "kind": "movie" },
            { "path": "/media/tapes", "kind": "tv" },
        ],
    }))
    .unwrap();
    assert_eq!(
        config.library,
        vec![
            LibraryConfig {
                path: PathBuf::from("/media/extras"),
                kind: LibraryKind::Movie,
            },
            LibraryConfig {
                path: PathBuf::from("/media/tapes"),
                kind: LibraryKind::Tv,
            },
        ]
    );

    let err = serde_json::from_value::<Config>(serde_json::json!({
        "library": [{ "path": "/media/x", "kind": "anime" }],
    }));
    assert!(err.is_err(), "an unknown kind must fail to parse");

    for kind in LibraryKind::ALL {
        assert_eq!(LibraryKind::parse(kind.as_str()), Some(*kind));
    }
}

/// A duplicate would mean two settings sections writing the same key, with the
/// second silently winning.
#[test]
fn writable_paths_are_unique() {
    let mut seen = std::collections::BTreeSet::new();
    for path in config_paths::ALL {
        assert!(seen.insert(*path), "{path:?} is listed twice");
    }
}

#[test]
fn notification_trigger_names_round_trip() {
    for trigger in NotificationTrigger::ALL {
        assert_eq!(NotificationTrigger::parse(trigger.as_str()), Some(*trigger));
    }
    assert_eq!(NotificationTrigger::parse("carrier-pigeon"), None);
}

/// Every trigger needs a label distinct from the others, or two different
/// events would read identically in a notification.
#[test]
fn notification_trigger_labels_are_distinct_and_human_readable() {
    let mut seen = std::collections::BTreeSet::new();
    for trigger in NotificationTrigger::ALL {
        let label = trigger.label();
        assert_ne!(
            label,
            trigger.as_str(),
            "{trigger:?}'s label should read as prose, not repeat its wire spelling"
        );
        assert!(
            seen.insert(label),
            "{label:?} is used by more than one trigger"
        );
    }
}

/// Every existing instance's `sharerr.toml` predates this field entirely —
/// the default must keep firing on everything it already fired on, or an
/// upgrade silently goes quiet on notifications an operator never touched.
#[test]
fn notifications_default_enables_every_trigger() {
    assert_eq!(
        NotificationsConfig::default().triggers,
        NotificationTrigger::ALL.to_vec()
    );
}

/// The one field this struct exists to carry a real credential in must
/// never appear verbatim in a `Debug` print — its presence still has to
/// be visible, so `None` and `Some` render differently, just not the
/// value inside `Some`.
#[test]
fn peer_import_debug_never_prints_the_gossip_key() {
    let with_key = PeerImport {
        label: "Sam".to_owned(),
        gossip_key: Some("sam-issued-us-this".to_owned()),
        ..Default::default()
    };
    let printed = format!("{with_key:?}");
    assert!(!printed.contains("sam-issued-us-this"), "{printed}");
    assert!(
        printed.contains("Some"),
        "presence must still show: {printed}"
    );

    let without_key = PeerImport::default();
    assert!(format!("{without_key:?}").contains("None"));
}

/// `Config::peers` must never round-trip back out through `Config`'s own
/// `Serialize` impl once populated — see the field's own doc comment.
/// `export_config` and any future generic `Config` consumer rely on this.
#[test]
fn config_peers_never_serializes_even_when_populated() {
    let config = Config {
        peers: vec![PeerImport {
            label: "Sam".to_owned(),
            gossip_key: Some("sam-issued-us-this".to_owned()),
            ..Default::default()
        }],
        ..Config::default()
    };
    let document = serde_json::to_value(&config).unwrap();
    assert!(document.get("peers").is_none(), "{document:#}");
}

/// `PeerImportDocument` exists so the write side (this) and the read side
/// (`Config::peers`, `ConfigFile::clear_peers`'s `Edit::unset("peers")`)
/// can never spell the `[[peers]]` key differently — proven here by
/// parsing what it actually writes back with the same `toml_edit` layer
/// `ConfigFile` uses, rather than trusting the two sides by inspection.
#[test]
fn peer_import_document_writes_the_key_every_other_reader_expects() {
    let document = PeerImportDocument {
        peers: vec![peer_import("Sam")],
    };
    let text = document.to_toml().unwrap();

    let parsed: toml_edit::DocumentMut = text.parse().unwrap();
    let peers = parsed
        .get("peers")
        .expect("must round-trip under exactly the key ConfigFile::clear_peers unsets");
    assert_eq!(
        peers
            .as_array_of_tables()
            .and_then(|tables| tables.get(0))
            .and_then(|table| table.get("label"))
            .and_then(|v| v.as_str()),
        Some("Sam")
    );
}

/// [`Config::take_peers`] both returns and clears — the two are meant to
/// happen as one step, not read-then-clear as two calls a future editor
/// could reorder or split.
#[test]
fn take_peers_empties_the_field_it_returns() {
    let mut config = Config {
        peers: vec![peer_import("Sam")],
        ..Config::default()
    };
    let taken = config.take_peers();
    assert_eq!(taken.len(), 1);
    assert!(config.peers.is_empty());
}

fn peer_import(label: &str) -> PeerImport {
    PeerImport {
        label: label.to_owned(),
        ..Default::default()
    }
}

#[test]
fn public_base_url_is_the_advertised_address_when_one_is_set() {
    let mut config = Config::default();
    config.tracker.advertised_host = Some("seed.example".to_owned());
    config.tracker.port = Some(8478);
    assert_eq!(config.public_base_url(), "http://seed.example:8478");
}

#[test]
fn every_backend_has_a_display_name_with_its_own_capitalisation() {
    assert_eq!(TorrentBackend::Qbittorrent.display_name(), "qBittorrent");
    assert_eq!(TorrentBackend::Transmission.display_name(), "Transmission");
    assert_eq!(TorrentBackend::Rtorrent.display_name(), "rTorrent");
}

#[test]
fn ip_range_matches_its_block_and_nothing_else() {
    let block: IpRange = "172.18.0.0/16".parse().unwrap();
    assert!(block.contains("172.18.4.9".parse().unwrap()));
    assert!(!block.contains("172.19.0.1".parse().unwrap()));
    // A dual-stack listener reports an IPv4 client in IPv6 form.
    assert!(block.contains("::ffff:172.18.0.2".parse().unwrap()));
    assert!(!block.contains("fd00::1".parse().unwrap()));

    let single: IpRange = "10.0.0.5".parse().unwrap();
    assert!(single.contains("10.0.0.5".parse().unwrap()));
    assert!(!single.contains("10.0.0.6".parse().unwrap()));

    let everything: IpRange = "::/0".parse().unwrap();
    assert!(everything.contains("2001:db8::1".parse().unwrap()));

    let ula: IpRange = "fd00::/8".parse().unwrap();
    assert!(ula.contains("fd12::1".parse().unwrap()));
    assert!(!ula.contains("fe80::1".parse().unwrap()));
}

#[test]
fn each_arr_app_has_its_own_credential_and_url_and_a_directory_has_neither() {
    use crate::MediaSource::{Directory, Radarr, Sonarr};
    assert_eq!(
        secret_keys::credential_for(Sonarr),
        Some(secret_keys::SONARR_API_KEY)
    );
    assert_eq!(
        secret_keys::credential_for(Radarr),
        Some(secret_keys::RADARR_API_KEY)
    );
    assert_eq!(
        config_paths::url_for(Radarr),
        Some(config_paths::RADARR_URL)
    );
    assert_eq!(secret_keys::credential_for(Directory), None);
    assert_eq!(config_paths::url_for(Directory), None);
}

#[test]
fn a_tracker_token_must_fit_one_url_segment_and_other_secrets_need_not() {
    let token = secret_keys::TRACKER_TOKEN;
    assert!(secret_keys::validate_value(token, "0af9-_.~").is_ok());
    for bad in ["ab/cd+ef==", "a?b", "a#b", "a%20b"] {
        assert!(secret_keys::validate_value(token, bad).is_err(), "{bad}");
    }
    assert!(secret_keys::validate_value(secret_keys::SONARR_API_KEY, "ab/cd+ef==").is_ok());
}

/// Both spellings are read back from outside this crate: the variable by
/// the operator's environment, the key from vaults already written.
#[test]
fn env_var_names_and_peer_gossip_keys_keep_their_spelling() {
    assert_eq!(
        config_paths::env_var("tracker.advertised_host"),
        "SHARERR_TRACKER__ADVERTISED_HOST"
    );
    assert_eq!(secret_keys::peer_gossip_key(7), "peer.gossip.7");
}

#[test]
fn the_poll_and_sync_floors_raise_a_short_interval_and_keep_a_long_one() {
    let gluetun = |poll_secs| GluetunConfig {
        poll_secs,
        ..GluetunConfig::default()
    };
    assert_eq!(
        gluetun(1).effective_poll_secs(),
        GluetunConfig::MIN_POLL_SECS
    );
    assert_eq!(gluetun(45).effective_poll_secs(), 45);

    let sync = |interval_secs| SyncConfig {
        interval_secs,
        ..SyncConfig::default()
    };
    assert_eq!(
        sync(5).effective_interval_secs(),
        SyncConfig::MIN_INTERVAL_SECS
    );
    assert_eq!(sync(900).effective_interval_secs(), 900);
}

/// The dashboard's next-sync estimate reads this, so it must be the
/// interval the loop actually runs at, not the one typed.
#[test]
fn sync_every_is_the_floored_interval_and_none_while_off() {
    let config = |enabled, interval_secs| Config {
        sync: SyncConfig {
            enabled,
            interval_secs,
        },
        ..Config::default()
    };
    assert_eq!(
        config(true, 5).sync_every(),
        Some(SyncConfig::MIN_INTERVAL_SECS)
    );
    assert_eq!(config(true, 900).sync_every(), Some(900));
    assert_eq!(config(false, 900).sync_every(), None);
}

#[test]
fn the_gluetun_poller_runs_only_when_enabled_and_pointed_somewhere() {
    let url = Some(Url::parse("http://127.0.0.1:8000").unwrap());
    let gluetun = |enabled, control_url| GluetunConfig {
        enabled,
        control_url,
        ..GluetunConfig::default()
    };
    assert!(gluetun(true, url.clone()).is_active());
    assert!(!gluetun(false, url).is_active());
    assert!(!gluetun(true, None).is_active());
}

#[test]
fn a_config_still_naming_the_tracker_backend_says_it_was_removed() {
    let err = toml_edit::de::from_str::<Config>("[tracker]\nbackend = \"qbittorrent\"\n")
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("tracker.backend has been removed (was \"qbittorrent\")"),
        "{err}"
    );
}

#[test]
fn ip_range_refuses_what_is_not_one_and_round_trips_what_is() {
    for bad in ["proxy", "10.0.0.0/33", "fd00::/129", "10.0.0.0/x"] {
        assert!(bad.parse::<IpRange>().is_err(), "{bad} parsed");
    }
    for good in ["10.0.0.0/8", "172.18.0.2", "fd00::/8"] {
        assert_eq!(good.parse::<IpRange>().unwrap().to_string(), good);
    }
}

#[test]
fn trusted_proxies_and_the_auth_header_load_from_toml() {
    let config: Config = toml_edit::de::from_str(
        "[server]\ntrusted_proxies = [\"172.18.0.0/16\"]\nauth_header = \"Remote-User\"\n",
    )
    .unwrap();
    assert!(config.server.trusts("172.18.0.3".parse().unwrap()));
    assert!(!config.server.trusts("192.168.1.2".parse().unwrap()));
    assert_eq!(config.server.auth_header, "Remote-User");
    assert!(
        !Config::default()
            .server
            .trusts("127.0.0.1".parse().unwrap())
    );
}
