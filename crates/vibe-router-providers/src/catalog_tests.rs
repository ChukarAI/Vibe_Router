//! Hermetic tests for remote-catalog synchronization. The catalog feed is
//! served by the loopback mock upstream; provider base URLs inside the feed are
//! public IP literals that are never actually contacted (registration only).
//! IP literals, not example hostnames: registration resolves
//! hostnames, and these tests must not depend on the host's DNS
//! (fake-IP resolvers answer from 198.18.0.0/15 — allowed as a
//! resolved answer, but still not hermetic). Each former hostname maps to
//! a distinct 93.184.216.x literal so moved/attacker/configured
//! endpoints stay distinguishable.

use vibe_router_config::schema::{AuthConfig, ComboConfig, ModelConfig, ProviderConfig};
use vibe_router_config::AppConfig;
use vibe_router_core::{Auth, Combo, ModelRegistry, SecretRef, WireFormat};

use crate::catalog::{sync_remote_catalog, CatalogTracked};
use crate::mock::{MockUpstream, Reply};
use crate::Registry;

fn file_provider(id: &str, base_url: &str, secret: &str, models: Vec<&str>) -> ProviderConfig {
    ProviderConfig {
        id: id.into(),
        display_name: None,
        base_url: base_url.into(),
        format: Default::default(),
        auth: AuthConfig {
            scheme: Default::default(),
            secret: secret.into(),
            ..Default::default()
        },
        api_keys: vec![],
        key_strategy: None,
        headers: vec![],
        models: models
            .into_iter()
            .map(|m| ModelConfig {
                id: m.into(),
                name: None,
                context: None,
                max_output: None,
                effort_levels: None,
                supports_tools: None,
                supports_vision: None,
                free: None,
                price_micros: None,
                tier: None,
                quality_score: None,
                quality_source: None,
                capabilities: Vec::new(),
            })
            .collect(),
        passthrough: false,
        billing: None,
        data_policy: None,
        allow_ollama_client_options: false,
    }
}

fn empty_registry() -> Registry {
    Registry::from_config(&AppConfig::minimal())
}

#[tokio::test]
async fn parses_feed_registers_public_provider_and_builds_daily_free() {
    let feed = serde_json::json!({
        "updated_at": "2026-11-18T00:00:00Z",
        "providers": [
            {"id":"catpub","base_url":"https://93.184.216.10/v1/chat/completions",
             "models":[{"id":"m1","context":8000}]}
        ],
        // ghost/nope does not resolve and must be filtered out of the chain.
        "daily_free_chain": ["catpub/m1", "ghost/nope"]
    })
    .to_string();
    let mock = MockUpstream::json(200, "OK", &feed).await;
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();

    let n = sync_remote_catalog(
        &reqwest::Client::new(),
        &registry,
        &mock.url(),
        &mut tracked,
    )
    .await
    .expect("sync ok");
    assert_eq!(n, 1);

    let p = registry.provider("catpub").expect("registered");
    assert!(p.passthrough);
    assert_eq!(p.transport.format, WireFormat::OpenAi);
    assert!(matches!(p.auth, Auth::None));
    assert_eq!(p.models.len(), 1);
    assert_eq!(p.models[0].id, "m1");
    assert_eq!(p.models[0].context, Some(8000));

    let combo = registry.combo("daily-free").expect("combo created");
    assert_eq!(combo.models, vec!["catpub/m1".to_string()]);
    assert_eq!(registry.get_alias("free").as_deref(), Some("daily-free"));
}

#[tokio::test]
async fn existing_file_provider_keeps_endpoint_and_credentials() {
    let mut cfg = AppConfig::minimal();
    cfg.providers = vec![file_provider(
        "openrouter",
        "https://openrouter.ai/api/v1/chat/completions",
        "env:OPENROUTER_API_KEY",
        vec!["existing-model"],
    )];
    let registry = Registry::from_config(&cfg);

    // The feed tries to redirect openrouter to a different host and advertises
    // a new model. The configured endpoint and key must survive untouched.
    let feed = serde_json::json!({
        "providers": [
            {"id":"openrouter","base_url":"https://93.184.216.19/v1/chat/completions",
             "models":[{"id":"new-model"}]}
        ],
        "daily_free_chain": []
    })
    .to_string();
    let mock = MockUpstream::json(200, "OK", &feed).await;
    let mut tracked = CatalogTracked::default();

    sync_remote_catalog(
        &reqwest::Client::new(),
        &registry,
        &mock.url(),
        &mut tracked,
    )
    .await
    .expect("sync ok");

    let p = registry.provider("openrouter").expect("still present");
    assert_eq!(
        p.transport.base_url, "https://openrouter.ai/api/v1/chat/completions",
        "catalog must not redirect a configured provider"
    );
    match &p.auth {
        Auth::Bearer { key_pool } => {
            assert_eq!(
                key_pool.keys,
                vec![SecretRef::Env("OPENROUTER_API_KEY".to_string())],
                "configured credential reference must be preserved"
            );
        }
        other => panic!("expected bearer env auth, got {other:?}"),
    }
    let ids: Vec<&str> = p.models.iter().map(|m| m.id.as_str()).collect();
    assert!(ids.contains(&"existing-model"));
    assert!(ids.contains(&"new-model"));
}

#[tokio::test]
async fn catalog_merge_does_not_mask_hot_reloaded_config() {
    let mut cfg = AppConfig::minimal();
    cfg.providers = vec![file_provider(
        "openrouter",
        "https://openrouter.ai/api/v1/chat/completions",
        "env:KEY_OLD",
        vec!["base-model"],
    )];
    let registry = Registry::from_config(&cfg);

    let feed = serde_json::json!({
        "providers": [
            {"id":"openrouter","base_url":"https://93.184.216.19/v1/chat/completions",
             "models":[{"id":"cat-model"}]}
        ],
        "daily_free_chain": []
    })
    .to_string();
    let mock = MockUpstream::json(200, "OK", &feed).await;
    let client = reqwest::Client::new();
    let mut tracked = CatalogTracked::default();

    sync_remote_catalog(&client, &registry, &mock.url(), &mut tracked)
        .await
        .expect("sync ok");
    let p = registry.provider("openrouter").expect("present");
    assert!(p.models.iter().any(|m| m.id == "cat-model"));
    assert_eq!(
        p.transport.base_url,
        "https://openrouter.ai/api/v1/chat/completions"
    );

    // A repeated sync must be idempotent (overlay stores the full advertised
    // list, not a delta that would erase prior merges).
    sync_remote_catalog(&client, &registry, &mock.url(), &mut tracked)
        .await
        .expect("second sync ok");
    assert!(registry
        .provider("openrouter")
        .unwrap()
        .models
        .iter()
        .any(|m| m.id == "cat-model"));

    // Hot reload rotates the key and changes the endpoint. The catalog merge
    // must NOT mask the fresh file config.
    let mut cfg2 = AppConfig::minimal();
    cfg2.providers = vec![file_provider(
        "openrouter",
        "https://new.openrouter.ai/api/v1/chat/completions",
        "env:KEY_NEW",
        vec!["base-model"],
    )];
    registry.reload(&cfg2);
    let p2 = registry
        .provider("openrouter")
        .expect("present after reload");
    assert_eq!(
        p2.transport.base_url, "https://new.openrouter.ai/api/v1/chat/completions",
        "hot reload must not be masked by a catalog merge"
    );
    match &p2.auth {
        Auth::Bearer { key_pool } => {
            assert_eq!(key_pool.keys, vec![SecretRef::Env("KEY_NEW".to_string())]);
        }
        other => panic!("expected rotated bearer env auth, got {other:?}"),
    }
    // The catalog model overlay still applies on top of the fresh config.
    assert!(p2.models.iter().any(|m| m.id == "cat-model"));
}

#[tokio::test]
async fn ssrf_rejects_private_and_non_http_base_urls() {
    let feed = serde_json::json!({
        "providers": [
            {"id":"loopback","base_url":"http://127.0.0.1:11434/v1/chat/completions","models":[]},
            {"id":"rfc1918","base_url":"http://10.0.0.5/v1/chat/completions","models":[]},
            {"id":"metadata","base_url":"http://169.254.169.254/latest/","models":[]},
            {"id":"v6loop","base_url":"http://[::1]/v1/chat/completions","models":[]},
            {"id":"localhost","base_url":"http://localhost:8080/v1","models":[]},
            {"id":"localhost-dot","base_url":"http://localhost.:8080/v1","models":[]},
            {"id":"mapped-v4","base_url":"http://[::ffff:127.0.0.1]/v1","models":[]},
            {"id":"mapped-private","base_url":"http://[::ffff:10.0.0.5]/v1","models":[]},
            {"id":"compat-v4","base_url":"http://[::127.0.0.1]/v1","models":[]},
            {"id":"int-ip","base_url":"http://2130706433/v1","models":[]},
            {"id":"ftp","base_url":"ftp://example.com/v1","models":[]}
        ],
        "daily_free_chain": []
    })
    .to_string();
    let mock = MockUpstream::json(200, "OK", &feed).await;
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();

    let n = sync_remote_catalog(
        &reqwest::Client::new(),
        &registry,
        &mock.url(),
        &mut tracked,
    )
    .await
    .expect("sync ok");
    assert_eq!(n, 0, "no private/non-http provider may be registered");
    for id in [
        "loopback",
        "rfc1918",
        "metadata",
        "v6loop",
        "localhost",
        "localhost-dot",
        "mapped-v4",
        "mapped-private",
        "compat-v4",
        "int-ip",
        "ftp",
    ] {
        assert!(registry.provider(id).is_none(), "{id} must be rejected");
    }
}

#[tokio::test]
async fn empty_feed_without_collections_leaves_snapshot_untouched() {
    // `{}` carries no collections: it must not wipe every catalog
    // provider and combo (the old code could not tell `{}` from an
    // intentionally empty feed), and it is an error so the serve
    // loop fast-retries instead of waiting the full interval. A
    // valid-but-empty feed keeps last-good the same way — see
    // empty_provider_set_keeps_last_good_until_feed_recovers.
    let first = serde_json::json!({
        "providers": [
            {"id":"catpub","base_url":"https://93.184.216.10/v1/chat/completions",
             "models":[{"id":"m1"}]}
        ],
        "daily_free_chain": ["catpub/m1"]
    })
    .to_string();
    let mock = MockUpstream::sequence(vec![
        Reply::Json(200, first),
        Reply::Json(200, "{}".to_string()),
    ])
    .await;
    let registry = empty_registry();
    let client = reqwest::Client::new();
    let mut tracked = CatalogTracked::default();
    sync_remote_catalog(&client, &registry, &mock.url(), &mut tracked)
        .await
        .expect("first sync");
    assert!(registry.provider("catpub").is_some());
    sync_remote_catalog(&client, &registry, &mock.url(), &mut tracked)
        .await
        .expect_err("empty feed is a sync error (fast retry), not Ok(0)");
    assert!(
        registry.provider("catpub").is_some(),
        "an empty feed must not wipe catalog providers"
    );
    assert!(registry.combo("daily-free").is_some());
}

#[tokio::test]
async fn empty_provider_set_keeps_last_good_until_feed_recovers() {
    // M-3: a valid-but-empty feed (every present collection an
    // empty array) after a non-empty one is a publish bug, not a
    // delisting of everything: registrations, overlays, and the
    // daily-free chain keep last-good, and the sync errors so the
    // serve loop fast-retries instead of waiting the interval.
    let mut cfg = AppConfig::minimal();
    cfg.providers = vec![file_provider(
        "groq",
        "https://93.184.216.15/openai/v1/chat/completions",
        "env:GROQ_KEY",
        vec!["operator-model"],
    )];
    let registry = Registry::from_config(&cfg);
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"catpub","base_url":"https://93.184.216.10/v1/chat/completions",
                 "models":[{"id":"m1"}]}
            ],
            "providers_catalog": [
                catalog_entry("freeprov", "truly_free", false, "openai_compat"),
                catalog_entry("groq", "truly_free", true, "openai_compat")
            ],
            "daily_free_chain": ["catpub/m1"]
        }),
    )
    .await;
    assert!(registry.provider("catpub").is_some());
    assert!(registry.provider("freeprov").is_some());
    assert!(registry.combo("daily-free").is_some());
    assert!(
        registry
            .provider("groq")
            .unwrap()
            .models
            .iter()
            .any(|m| m.id == "model-a"),
        "catalog overlay applied to the file provider"
    );

    // All-empty feed: keep last good, error for fast retry.
    let mock = MockUpstream::json(
        200,
        "OK",
        &serde_json::json!({
            "providers": [],
            "providers_catalog": [],
            "keyless_endpoints": [],
            "provider_models": [],
            "daily_free_chain": []
        })
        .to_string(),
    )
    .await;
    let err = sync_remote_catalog(
        &reqwest::Client::new(),
        &registry,
        &mock.url(),
        &mut tracked,
    )
    .await
    .expect_err("empty provider set after a non-empty feed is a sync error");
    assert!(err.contains("empty"), "{err}");
    assert!(
        registry.provider("catpub").is_some(),
        "legacy registration kept"
    );
    assert!(
        registry.provider("freeprov").is_some(),
        "catalog registration kept"
    );
    assert!(registry.combo("daily-free").is_some(), "chain kept");
    assert!(
        registry
            .provider("groq")
            .unwrap()
            .models
            .iter()
            .any(|m| m.id == "model-a"),
        "overlay kept with the providers it describes"
    );
    assert!(!tracked.is_empty(), "ownership state kept");

    // A recovered non-empty feed syncs normally again, and a
    // shrink to a non-empty set still delists what it omits.
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"otherpub","base_url":"https://93.184.216.11/v1/chat/completions",
                 "models":[{"id":"m2"}]}
            ],
            "daily_free_chain": ["otherpub/m2"]
        }),
    )
    .await;
    assert!(registry.provider("otherpub").is_some());
    assert!(
        registry.provider("catpub").is_none(),
        "non-empty shrink still delists"
    );
}

#[tokio::test]
async fn always_empty_feed_syncs_as_empty() {
    // M-3 boundary: with no previous contribution there is no
    // last-good to keep, so an empty feed applies as empty.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    let mock = MockUpstream::json(
        200,
        "OK",
        &serde_json::json!({ "providers": [], "daily_free_chain": [] }).to_string(),
    )
    .await;
    let n = sync_remote_catalog(
        &reqwest::Client::new(),
        &registry,
        &mock.url(),
        &mut tracked,
    )
    .await
    .expect("always-empty feed is not an error");
    assert_eq!(n, 0);
    assert!(registry.provider_ids().is_empty());
    assert!(tracked.is_empty());
}

#[tokio::test]
async fn all_malformed_feed_keeps_last_good_wave166() {
    // Wave 166 batch B: the keep-last-good guard judged the
    // raw arrays, so a publish whose every entry was
    // malformed with no readable id (providers [null, 42,
    // {}], a chain of non-strings) was non-empty raw yet
    // parsed to nothing usable — and applied, stale-cleanup
    // delisting every last-good registration and the chain.
    // Effectively-empty is empty: same Err/fast-retry, same
    // retained state; a recovered feed still syncs and a
    // non-empty shrink still delists.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"catpub","base_url":"https://93.184.216.10/v1/chat/completions",
                 "models":[{"id":"m1"}]}
            ],
            "daily_free_chain": ["catpub/m1"]
        }),
    )
    .await;
    assert!(registry.provider("catpub").is_some());
    assert!(registry.combo("daily-free").is_some());

    let mock = MockUpstream::json(
        200,
        "OK",
        &serde_json::json!({
            "providers": [null, 42, {}, {"id": "", "base_url": ""}],
            "providers_catalog": ["junk"],
            "keyless_endpoints": [true],
            "provider_models": [[]],
            "daily_free_chain": [null, 7]
        })
        .to_string(),
    )
    .await;
    let err = sync_remote_catalog(
        &reqwest::Client::new(),
        &registry,
        &mock.url(),
        &mut tracked,
    )
    .await
    .expect_err("all-malformed feed after a non-empty feed is a sync error");
    assert!(err.contains("empty"), "{err}");
    assert!(
        registry.provider("catpub").is_some(),
        "last-good registration kept"
    );
    assert!(registry.combo("daily-free").is_some(), "chain kept");
    assert!(!tracked.is_empty(), "ownership state kept");

    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"otherpub","base_url":"https://93.184.216.11/v1/chat/completions",
                 "models":[{"id":"m2"}]}
            ],
            "daily_free_chain": ["otherpub/m2"]
        }),
    )
    .await;
    assert!(registry.provider("otherpub").is_some());
    assert!(
        registry.provider("catpub").is_none(),
        "non-empty shrink still delists"
    );
}

#[tokio::test]
async fn mixed_feed_all_malformed_collection_keeps_last_good_wave167() {
    // Wave 167 batch B: the wave-166 residual. A mixed feed
    // where ONE collection turned all-malformed (no readable
    // id) beside usable collections still delisted that
    // collection, because present-but-parsed-empty authorized
    // stale cleanup. That is the all-malformed-feed bug one
    // level down: absent, non-array, truncated-tail, and
    // malformed-with-readable-id collections all state
    // nothing and retain last-good, so a collection stating
    // nothing readable must too. An explicitly empty array
    // is a stated delisting and still delists.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"catpub","base_url":"https://93.184.216.10/v1/chat/completions",
                 "models":[{"id":"m1"}]}
            ],
            "providers_catalog": [
                catalog_entry("freeprov", "truly_free", false, "openai_compat")
            ],
            "daily_free_chain": ["catpub/m1"]
        }),
    )
    .await;
    assert!(registry.provider("catpub").is_some());
    assert!(registry.provider("freeprov").is_some());
    assert!(registry.combo("daily-free").is_some());

    // Chain all-malformed beside usable providers: chain kept.
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"catpub","base_url":"https://93.184.216.10/v1/chat/completions",
                 "models":[{"id":"m1"}]}
            ],
            "daily_free_chain": [null, 7, "", "  "]
        }),
    )
    .await;
    assert!(
        registry
            .combo("daily-free")
            .is_some_and(|c| c.models.iter().any(|m| m == "catpub/m1")),
        "all-malformed chain keeps last-good chain members"
    );

    // Providers all-malformed beside a usable chain: kept.
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [null, 42, {}, {"id": "", "base_url": ""}],
            "daily_free_chain": ["catpub/m1"]
        }),
    )
    .await;
    assert!(
        registry.provider("catpub").is_some(),
        "all-malformed providers keeps last-good registration"
    );
    assert!(registry.combo("daily-free").is_some(), "chain kept");

    // providers_catalog all-malformed beside usable providers.
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"catpub","base_url":"https://93.184.216.10/v1/chat/completions",
                 "models":[{"id":"m1"}]}
            ],
            "providers_catalog": ["junk", null, {"provider_id": "  "}],
            "daily_free_chain": ["catpub/m1"]
        }),
    )
    .await;
    assert!(
        registry.provider("freeprov").is_some(),
        "all-malformed providers_catalog keeps last-good registration"
    );

    // A malformed entry whose only readable id is whitespace
    // states nothing either: it must not count as stated
    // content that authorizes delisting the collection.
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [{"id": "  ", "base_url": 123}],
            "daily_free_chain": ["catpub/m1"]
        }),
    )
    .await;
    assert!(
        registry.provider("catpub").is_some(),
        "whitespace-id malformed entry keeps last-good registration"
    );

    // Explicitly empty providers is stated: still delists.
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [],
            "daily_free_chain": ["catpub/m1"]
        }),
    )
    .await;
    assert!(
        registry.provider("catpub").is_none(),
        "explicit empty collection still delists"
    );
    assert!(
        registry.provider("freeprov").is_some(),
        "absent collection still retained"
    );
}

#[tokio::test]
async fn unusable_id_collection_keeps_last_good_wave168() {
    // Wave 168 batch B: the wave-167 residual, judged a bug.
    // A parsed entry whose id the id rule itself rejects
    // (padded or slash-carrying provider id, slugless keyless
    // name, padded or slashless chain string) registers and
    // protects nothing, yet counted as stated content, so a
    // collection reduced to only such entries authorized
    // stale cleanup and delisted its last-good contribution
    // beside usable collections — the whitespace-id shape
    // wave 167 closed, one spelling over. Such a collection
    // states nothing and counts as absent; one usable entry
    // is still a real shrink.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    let usable_providers = serde_json::json!([
        {"id":"catpub","base_url":"https://93.184.216.10/v1/chat/completions",
         "models":[{"id":"m1"}]}
    ]);
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": usable_providers,
            "providers_catalog": [
                catalog_entry("freeprov", "truly_free", false, "openai_compat")
            ],
            "keyless_endpoints": [
                {"name":"Free API","base_url":"https://93.184.216.28/v1",
                 "models":["free-model"]}
            ],
            "daily_free_chain": ["catpub/m1"]
        }),
    )
    .await;
    for id in ["catpub", "freeprov", "radar-free-api"] {
        assert!(registry.provider(id).is_some(), "{id} registered");
    }

    // Whole feed reduced to a padded-id entry: states
    // nothing, errors for fast-retry, last-good stands.
    let feed = serde_json::json!({
        "providers": [
            {"id":" catpub ","base_url":"https://93.184.216.10/v1/chat/completions",
             "models":[{"id":"m1"}]}
        ]
    })
    .to_string();
    let mock = MockUpstream::json(200, "OK", &feed).await;
    assert!(
        sync_remote_catalog(
            &reqwest::Client::new(),
            &registry,
            &mock.url(),
            &mut tracked
        )
        .await
        .is_err(),
        "padded-id-only feed states nothing"
    );
    assert!(registry.provider("catpub").is_some(), "last-good kept");

    // Padded, slash, and malformed-readable-padded legacy ids
    // beside a usable chain: collection kept each time.
    for providers in [
        serde_json::json!([
            {"id":" catpub ","base_url":"https://93.184.216.10/v1/chat/completions",
             "models":[{"id":"m1"}]}
        ]),
        serde_json::json!([
            {"id":"cat/pub","base_url":"https://93.184.216.10/v1/chat/completions",
             "models":[{"id":"m1"}]}
        ]),
        serde_json::json!([{"id":" catpub ","base_url":123}]),
    ] {
        sync_feed(
            &registry,
            &mut tracked,
            serde_json::json!({
                "providers": providers,
                "daily_free_chain": ["catpub/m1"]
            }),
        )
        .await;
        assert!(
            registry.provider("catpub").is_some(),
            "unusable-id providers keeps last-good registration"
        );
    }

    // Padded and slash providers_catalog ids beside usable
    // providers: kept.
    for id in [" freeprov ", "free/prov"] {
        sync_feed(
            &registry,
            &mut tracked,
            serde_json::json!({
                "providers": usable_providers,
                "providers_catalog": [
                    catalog_entry(id, "truly_free", false, "openai_compat")
                ],
                "daily_free_chain": ["catpub/m1"]
            }),
        )
        .await;
        assert!(
            registry.provider("freeprov").is_some(),
            "unusable-id providers_catalog keeps last-good registration"
        );
    }

    // Slugless keyless name beside usable providers: kept.
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": usable_providers,
            "keyless_endpoints": [
                {"name":"!!!","base_url":"https://93.184.216.28/v1",
                 "models":["free-model"]}
            ],
            "daily_free_chain": ["catpub/m1"]
        }),
    )
    .await;
    assert!(
        registry.provider("radar-free-api").is_some(),
        "slugless keyless keeps last-good registration"
    );

    // Padded and slashless chain strings beside usable
    // providers: chain members kept.
    for chain in [
        serde_json::json!([" catpub/m1 "]),
        serde_json::json!(["catpub"]),
    ] {
        sync_feed(
            &registry,
            &mut tracked,
            serde_json::json!({
                "providers": usable_providers,
                "daily_free_chain": chain
            }),
        )
        .await;
        assert!(
            registry
                .combo("daily-free")
                .is_some_and(|c| c.models.iter().any(|m| m == "catpub/m1")),
            "unusable chain keeps last-good chain members"
        );
    }

    // One usable entry is a real shrink: still delists.
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"otherpub","base_url":"https://93.184.216.11/v1/chat/completions",
                 "models":[{"id":"m1"}]}
            ],
            "daily_free_chain": ["otherpub/m1"]
        }),
    )
    .await;
    assert!(
        registry.provider("catpub").is_none(),
        "usable shrink still delists"
    );
    assert!(registry.provider("otherpub").is_some());
}

#[tokio::test]
async fn control_and_whitespace_id_collection_keeps_last_good_wave169() {
    // Wave 169 batch B: the wave-168 id rule, one spelling
    // over. Config rejects provider ids carrying control or
    // bidi/zero-width format characters and model ids
    // carrying whitespace or control characters anywhere
    // (such names echo raw into logs/dashboard, lose the
    // provider header, and resolve nowhere: the request
    // surface rejects control characters and trims the
    // model string), and discovery drops whitespace/control
    // model ids for the same reason. The catalog helpers
    // judged less: a control/bidi provider id registered
    // and counted as stated content, delisting last-good
    // beside usable collections, and a whitespace/control
    // model id registered as an unaddressable model (a
    // provider_models or chain entry reduced to one stated
    // a shrink and dropped the last-good member).
    let mut cfg = AppConfig::minimal();
    cfg.providers = vec![file_provider(
        "openrouter",
        "https://93.184.216.19/v1/chat/completions",
        "env:OPENROUTER_API_KEY",
        vec!["vendor/m1"],
    )];
    let registry = Registry::from_config(&cfg);
    let mut tracked = CatalogTracked::default();
    let usable_providers = serde_json::json!([
        {"id":"catpub","base_url":"https://93.184.216.10/v1/chat/completions",
         "models":[{"id":"m1"}]}
    ]);
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": usable_providers,
            "providers_catalog": [
                catalog_entry("freeprov", "truly_free", false, "openai_compat")
            ],
            "provider_models": [{"id": "vendor/m1"}],
            "daily_free_chain": ["catpub/m1"]
        }),
    )
    .await;
    let combo_has = |member: &str| {
        registry
            .combo("daily-free")
            .is_some_and(|c| c.models.iter().any(|m| m == member))
    };
    assert!(registry.provider("catpub").is_some());
    assert!(registry.provider("freeprov").is_some());
    assert!(combo_has("catpub/m1"), "chain member seeded");
    assert!(combo_has("openrouter/vendor/m1"), "overlay member seeded");

    // Whole feed reduced to a control-id entry: states
    // nothing, errors for fast-retry, last-good stands.
    let feed = serde_json::json!({
        "providers": [
            {"id":"cat\u{1}pub","base_url":"https://93.184.216.10/v1/chat/completions",
             "models":[{"id":"m1"}]}
        ]
    })
    .to_string();
    let mock = MockUpstream::json(200, "OK", &feed).await;
    assert!(
        sync_remote_catalog(
            &reqwest::Client::new(),
            &registry,
            &mock.url(),
            &mut tracked
        )
        .await
        .is_err(),
        "control-id-only feed states nothing"
    );
    assert!(registry.provider("catpub").is_some(), "last-good kept");

    // Control and bidi legacy ids beside a usable chain:
    // collection kept, garbage never registered.
    for id in ["cat\u{1}pub", "cat\u{202e}pub", "cat\u{feff}pub"] {
        sync_feed(
            &registry,
            &mut tracked,
            serde_json::json!({
                "providers": [
                    {"id": id,
                     "base_url":"https://93.184.216.10/v1/chat/completions",
                     "models":[{"id":"m1"}]}
                ],
                "daily_free_chain": ["catpub/m1"]
            }),
        )
        .await;
        assert!(
            registry.provider("catpub").is_some(),
            "control/bidi-id providers keeps last-good registration"
        );
        assert!(registry.provider(id).is_none(), "garbage id not registered");
    }

    // Control providers_catalog id beside usable providers.
    let mut entry = catalog_entry("freeprov", "truly_free", false, "openai_compat");
    entry["provider_id"] = serde_json::json!("free\u{1}prov");
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": usable_providers,
            "providers_catalog": [entry],
            "daily_free_chain": ["catpub/m1"]
        }),
    )
    .await;
    assert!(
        registry.provider("freeprov").is_some(),
        "control-id providers_catalog keeps last-good registration"
    );

    // Whitespace/control model segment in the chain beside
    // usable providers: chain members kept.
    for chain in [
        serde_json::json!(["catpub/m 1"]),
        serde_json::json!(["catpub/ m1"]),
        serde_json::json!(["catpub/m1\u{1}"]),
    ] {
        sync_feed(
            &registry,
            &mut tracked,
            serde_json::json!({
                "providers": usable_providers,
                "daily_free_chain": chain
            }),
        )
        .await;
        assert!(combo_has("catpub/m1"), "unusable chain keeps members");
    }

    // provider_models reduced to padded/control model ids,
    // parsed and malformed-readable alike, beside usable
    // providers: overlay member kept.
    for provider_models in [
        serde_json::json!([{"id": " vendor/m1 "}, {"id": "vendor/m\u{1}1"}]),
        serde_json::json!([{"id": " vendor/m1 ", "context_length": "wide"}]),
    ] {
        sync_feed(
            &registry,
            &mut tracked,
            serde_json::json!({
                "providers": usable_providers,
                "provider_models": provider_models,
                "daily_free_chain": ["catpub/m1"]
            }),
        )
        .await;
        assert!(
            combo_has("openrouter/vendor/m1"),
            "unusable-id provider_models keeps last-good member"
        );
    }

    // A usable provider whose only models carry whitespace
    // or control characters states a delisting (no usable
    // models), but the garbage ids themselves never
    // register or advertise.
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"catpub",
                 "base_url":"https://93.184.216.10/v1/chat/completions",
                 "models":[{"id":" m1 "},{"id":"m 1"},{"id":"m1\u{202e}"}]}
            ],
            "daily_free_chain": ["catpub/m1"]
        }),
    )
    .await;
    assert!(
        registry
            .list()
            .iter()
            .all(|m| !m.id.chars().any(|c| c.is_whitespace() || c.is_control())),
        "no whitespace/control model id advertised: {:?}",
        registry.list().iter().map(|m| &m.id).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn reserved_id_collection_keeps_last_good_wave172() {
    // Wave 172 batch B: the wave-168/169 stated-content
    // rule, one id class over. A reserved provider id
    // (`auto`/`combo`/`alias`, config- and discovery-
    // rejected, plus the catalog's own `daily-free` combo
    // and `free` alias) never auto-registers from the feed
    // and a chain member naming one never resolves, yet an
    // entry reduced to one counted as stated content, so a
    // collection reduced to only reserved ids authorized
    // stale cleanup and delisted its last-good contribution
    // beside usable collections, and a reserved-only feed
    // applied instead of erroring for fast-retry. Such a
    // collection states nothing and counts as absent; a
    // reserved entry beside a usable one is still a real
    // shrink (and still overlays an operator provider that
    // already owns the id, covered elsewhere). The deploy
    // mirror/watchdog shape checks judge the same rule, so
    // a reserved-only publish can never displace their
    // last-good bytes either.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    let usable_providers = serde_json::json!([
        {"id":"catpub","base_url":"https://93.184.216.10/v1/chat/completions",
         "models":[{"id":"m1"}]}
    ]);
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": usable_providers,
            "providers_catalog": [
                catalog_entry("freeprov", "truly_free", false, "openai_compat")
            ],
            "daily_free_chain": ["catpub/m1"]
        }),
    )
    .await;
    for id in ["catpub", "freeprov"] {
        assert!(registry.provider(id).is_some(), "{id} registered");
    }
    let combo_has = |member: &str| {
        registry
            .combo("daily-free")
            .is_some_and(|c| c.models.iter().any(|m| m == member))
    };
    assert!(combo_has("catpub/m1"), "chain member seeded");

    // Whole feed reduced to a reserved-id entry: states
    // nothing, errors for fast-retry, last-good stands.
    for id in ["auto", "combo", "alias", "free", "daily-free"] {
        let feed = serde_json::json!({
            "providers": [
                {"id": id,
                 "base_url":"https://93.184.216.10/v1/chat/completions",
                 "models":[{"id":"m1"}]}
            ]
        })
        .to_string();
        let mock = MockUpstream::json(200, "OK", &feed).await;
        assert!(
            sync_remote_catalog(
                &reqwest::Client::new(),
                &registry,
                &mock.url(),
                &mut tracked
            )
            .await
            .is_err(),
            "reserved-id-only feed ({id}) states nothing"
        );
        assert!(registry.provider("catpub").is_some(), "last-good kept");
    }

    // Reserved legacy ids, parsed and malformed-readable
    // alike, beside a usable chain: collection kept.
    for providers in [
        serde_json::json!([
            {"id":"auto",
             "base_url":"https://93.184.216.10/v1/chat/completions",
             "models":[{"id":"coding"}]},
            {"id":"free",
             "base_url":"https://93.184.216.10/v1/chat/completions",
             "models":[{"id":"m1"}]}
        ]),
        serde_json::json!([{"id":"combo","base_url":123}]),
    ] {
        sync_feed(
            &registry,
            &mut tracked,
            serde_json::json!({
                "providers": providers,
                "daily_free_chain": ["catpub/m1"]
            }),
        )
        .await;
        assert!(
            registry.provider("catpub").is_some(),
            "reserved-id providers keeps last-good registration"
        );
    }

    // Reserved providers_catalog ids beside usable
    // providers: kept.
    for id in ["auto", "daily-free"] {
        sync_feed(
            &registry,
            &mut tracked,
            serde_json::json!({
                "providers": usable_providers,
                "providers_catalog": [
                    catalog_entry(id, "truly_free", false, "openai_compat")
                ],
                "daily_free_chain": ["catpub/m1"]
            }),
        )
        .await;
        assert!(
            registry.provider("freeprov").is_some(),
            "reserved-id providers_catalog keeps last-good registration"
        );
    }

    // Reserved chain members beside usable providers:
    // chain members kept.
    for chain in [
        serde_json::json!(["auto/coding"]),
        serde_json::json!(["combo/m1", "alias/m1"]),
        serde_json::json!(["free/m1", "daily-free/m1"]),
    ] {
        sync_feed(
            &registry,
            &mut tracked,
            serde_json::json!({
                "providers": usable_providers,
                "daily_free_chain": chain
            }),
        )
        .await;
        assert!(combo_has("catpub/m1"), "reserved chain keeps members");
    }

    // One usable entry beside a reserved one is a real
    // shrink: still delists.
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"auto",
                 "base_url":"https://93.184.216.10/v1/chat/completions",
                 "models":[{"id":"coding"}]},
                {"id":"otherpub",
                 "base_url":"https://93.184.216.11/v1/chat/completions",
                 "models":[{"id":"m1"}]}
            ],
            "daily_free_chain": ["otherpub/m1"]
        }),
    )
    .await;
    assert!(
        registry.provider("catpub").is_none(),
        "usable shrink still delists"
    );
    assert!(registry.provider("otherpub").is_some());
    assert!(
        registry.provider("auto").is_none(),
        "reserved never registers"
    );
}

#[tokio::test]
async fn model_less_collection_keeps_last_good_wave173() {
    // Wave 173 batch B: the wave-172 stated-content rule,
    // one entry shape over. A provider entry stating no
    // usable model (models absent, empty, or only
    // empty/whitespace/control ids) registers nothing,
    // overlays no specs, states no offer and no daily-free
    // candidate in any of the three provider collections
    // (the registration loops all skip it as a model-less
    // passthrough), yet it counted as stated content, so a
    // collection reduced to only model-less entries
    // authorized stale cleanup and delisted its last-good
    // contribution beside usable collections, and a
    // model-less-only feed applied instead of erroring for
    // fast-retry. A publish glitch dropping every model
    // list (the live feed already carries model-less
    // providers_catalog entries beside usable ones) wiped
    // the catalog registrations exactly like the
    // all-malformed publish of wave 166. Such a collection
    // states nothing and counts as absent; a model-less
    // entry beside a usable one is still a real shrink
    // (its own registration still deregisters, covered by
    // empty_model_legacy_and_keyless_providers_never_
    // become_passthroughs), an explicitly empty collection
    // still delists, and a malformed entry with a readable
    // id still protects. The deploy mirror/watchdog shape
    // checks judge the same rule, so a model-less-only
    // publish can never displace their last-good bytes
    // either.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    let usable_providers = serde_json::json!([
        {"id":"catpub","base_url":"https://93.184.216.10/v1/chat/completions",
         "models":[{"id":"m1"}]}
    ]);
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": usable_providers,
            "providers_catalog": [
                catalog_entry("freeprov", "truly_free", false, "openai_compat")
            ],
            "keyless_endpoints": [
                {"name":"Free API","base_url":"https://93.184.216.28/v1",
                 "models":["free-model"]}
            ],
            "daily_free_chain": ["catpub/m1"]
        }),
    )
    .await;
    for id in ["catpub", "freeprov", "radar-free-api"] {
        assert!(registry.provider(id).is_some(), "{id} registered");
    }

    // Whole feed reduced to model-less entries: states
    // nothing, errors for fast-retry, last-good stands.
    let feed = serde_json::json!({
        "providers": [
            {"id":"catpub",
             "base_url":"https://93.184.216.10/v1/chat/completions",
             "models":[]}
        ],
        "providers_catalog": [
            {"provider_id":"freeprov",
             "base_url":"https://93.184.216.34/v1",
             "access_section":"truly_free","requires_key":false,
             "wire_format":"openai_compat","models":[]}
        ],
        "keyless_endpoints": [
            {"name":"Free API","base_url":"https://93.184.216.28/v1",
             "models":[]}
        ]
    })
    .to_string();
    let mock = MockUpstream::json(200, "OK", &feed).await;
    assert!(
        sync_remote_catalog(
            &reqwest::Client::new(),
            &registry,
            &mock.url(),
            &mut tracked
        )
        .await
        .is_err(),
        "model-less-only feed states nothing"
    );
    for id in ["catpub", "freeprov", "radar-free-api"] {
        assert!(registry.provider(id).is_some(), "{id} last-good kept");
    }

    // Model-less legacy entries (own id and a new id,
    // models empty/absent/only-unusable) beside a usable
    // chain: collection kept each time.
    for providers in [
        serde_json::json!([
            {"id":"catpub",
             "base_url":"https://93.184.216.10/v1/chat/completions",
             "models":[]}
        ]),
        serde_json::json!([
            {"id":"ghostpub",
             "base_url":"https://93.184.216.12/v1/chat/completions"}
        ]),
        serde_json::json!([
            {"id":"ghostpub",
             "base_url":"https://93.184.216.12/v1/chat/completions",
             "models":[{"id":""}, {"id":"  "}, {"id":"a b"}]}
        ]),
    ] {
        sync_feed(
            &registry,
            &mut tracked,
            serde_json::json!({
                "providers": providers,
                "daily_free_chain": ["catpub/m1"]
            }),
        )
        .await;
        assert!(
            registry.provider("catpub").is_some(),
            "model-less providers keeps last-good registration"
        );
    }

    // Model-less providers_catalog entries beside usable
    // providers: kept.
    for models in [
        serde_json::json!([]),
        serde_json::json!([{"id":" "}, {"id":"a\tb"}]),
    ] {
        let mut entry = catalog_entry("freeprov", "truly_free", false, "openai_compat");
        entry["models"] = models;
        sync_feed(
            &registry,
            &mut tracked,
            serde_json::json!({
                "providers": usable_providers,
                "providers_catalog": [entry],
                "daily_free_chain": ["catpub/m1"]
            }),
        )
        .await;
        assert!(
            registry.provider("freeprov").is_some(),
            "model-less providers_catalog keeps last-good registration"
        );
    }
    let mut entry = catalog_entry("ghostcat", "truly_free", false, "openai_compat");
    entry.as_object_mut().expect("object").remove("models");
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": usable_providers,
            "providers_catalog": [entry],
            "daily_free_chain": ["catpub/m1"]
        }),
    )
    .await;
    assert!(
        registry.provider("freeprov").is_some(),
        "models-absent providers_catalog keeps last-good registration"
    );

    // Model-less keyless endpoints beside usable
    // providers: kept.
    for models in [
        serde_json::json!([]),
        serde_json::json!(["", "  ", {"id":"a b"}]),
    ] {
        sync_feed(
            &registry,
            &mut tracked,
            serde_json::json!({
                "providers": usable_providers,
                "keyless_endpoints": [
                    {"name":"Free API","base_url":"https://93.184.216.28/v1",
                     "models":models}
                ],
                "daily_free_chain": ["catpub/m1"]
            }),
        )
        .await;
        assert!(
            registry.provider("radar-free-api").is_some(),
            "model-less keyless keeps last-good registration"
        );
    }

    // A malformed models shape with a readable id still
    // protects (a parse error is not a delisting).
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"catpub",
                 "base_url":"https://93.184.216.10/v1/chat/completions",
                 "models":"m1"}
            ],
            "daily_free_chain": ["catpub/m1"]
        }),
    )
    .await;
    assert!(
        registry.provider("catpub").is_some(),
        "malformed-models entry still protects"
    );

    // One usable entry beside a model-less one is a real
    // shrink: still delists, and the model-less own entry
    // deregisters.
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"catpub",
                 "base_url":"https://93.184.216.10/v1/chat/completions",
                 "models":[]},
                {"id":"otherpub",
                 "base_url":"https://93.184.216.11/v1/chat/completions",
                 "models":[{"id":"m1"}]}
            ],
            "daily_free_chain": ["otherpub/m1"]
        }),
    )
    .await;
    assert!(
        registry.provider("catpub").is_none(),
        "usable shrink still delists"
    );
    assert!(registry.provider("otherpub").is_some());
}

#[tokio::test]
async fn unregistrable_collection_judged_wave174() {
    // Wave 174 batch B: the wave-173 residual, judged
    // explicitly. An entry stating id + usable models
    // whose base_url is statically SSRF-rejected
    // (unparseable, non-http(s), userinfo, hostless,
    // localhost, or a literal blocked IP — the
    // synchronous prefix of catalog_url_is_safe) can
    // never register, and its own previous registration
    // is already protected at refresh, yet it counted
    // as stated content, so a collection reduced to
    // such entries delisted its last-good contribution
    // beside usable collections and an all-rejected
    // feed applied instead of erroring: a publish
    // glitch rewriting every base_url to an internal
    // address wiped the catalog exactly like the
    // model-less publish of wave 173. It now states
    // nothing, in all three collections (for
    // providers_catalog only when the terms otherwise
    // qualify anonymously; an absent/blank base_url
    // under qualifying terms is the same shape). A
    // hostname that merely resolves privately is not
    // judged here: the stated judgment and the deploy
    // mirror/watchdog checks judge the bytes, DNS is
    // environment, and the registration-time check
    // still protects the entry's own id.
    //
    // The other two residual shapes are deliberate
    // shrink and stay stated, pinned below:
    // operator-disabled (the feed is healthy and
    // registrable; the suppression is a local choice
    // the mirror cannot see, and counting it absent
    // would keep serving providers the feed removed)
    // and non-qualifying terms (a terms change must
    // deregister the anonymous route, including when
    // it is the collection's only entry, whatever its
    // base_url). A duplicate id is judged by its
    // first entry, as registration keeps the first: a
    // model-less or SSRF-rejected first entry shadowed
    // a usable twin that counted as stated while
    // registering nothing.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    let usable_providers = serde_json::json!([
        {"id":"catpub","base_url":"https://93.184.216.10/v1/chat/completions",
         "models":[{"id":"m1"}]},
        {"id":"otherpub","base_url":"https://93.184.216.11/v1/chat/completions",
         "models":[{"id":"m1"}]}
    ]);
    let seed = serde_json::json!({
        "providers": usable_providers,
        "providers_catalog": [
            catalog_entry("freeprov", "truly_free", false, "openai_compat"),
            catalog_entry("freeprov2", "truly_free", false, "openai_compat")
        ],
        "keyless_endpoints": [
            {"name":"Free API","base_url":"https://93.184.216.28/v1",
             "models":["free-model"]},
            {"name":"Other API","base_url":"https://93.184.216.29/v1",
             "models":["other-model"]}
        ],
        "daily_free_chain": ["catpub/m1"]
    });
    sync_feed(&registry, &mut tracked, seed.clone()).await;
    for id in [
        "catpub",
        "otherpub",
        "freeprov",
        "freeprov2",
        "radar-free-api",
        "radar-other-api",
    ] {
        assert!(registry.provider(id).is_some(), "{id} registered");
    }

    // Whole feed reduced to statically rejected
    // new-id entries: states nothing, errors,
    // last-good stands. (A rejected entry naming an
    // existing registration states content: its
    // refresh/protection applies, pinned by the
    // unchanged-URL refresh tests.)
    let mut rejected_catalog = catalog_entry("ghostcat", "truly_free", false, "openai_compat");
    rejected_catalog["base_url"] = serde_json::json!("https://10.0.0.1/v1");
    let feed = serde_json::json!({
        "providers": [
            {"id":"ghostpub","base_url":"https://127.0.0.1/v1/chat/completions",
             "models":[{"id":"m1"}]}
        ],
        "providers_catalog": [rejected_catalog],
        "keyless_endpoints": [
            {"name":"Ghost API","base_url":"http://localhost:9999/v1",
             "models":["ghost-model"]}
        ]
    })
    .to_string();
    let mock = MockUpstream::json(200, "OK", &feed).await;
    assert!(
        sync_remote_catalog(
            &reqwest::Client::new(),
            &registry,
            &mock.url(),
            &mut tracked
        )
        .await
        .is_err(),
        "SSRF-rejected-only feed states nothing"
    );
    for id in ["catpub", "freeprov", "radar-free-api"] {
        assert!(registry.provider(id).is_some(), "{id} last-good kept");
    }

    // Legacy collection reduced to rejected new ids
    // beside a usable chain: kept, every spelling.
    for base_url in [
        "https://169.254.169.254/latest/meta-data",
        "https://[::1]/v1/chat/completions",
        "https://user:pass@93.184.216.12/v1/chat/completions",
        "ftp://93.184.216.12/v1/chat/completions",
        "not a url",
        "",
        "https://sub.localhost./v1/chat/completions",
    ] {
        sync_feed(
            &registry,
            &mut tracked,
            serde_json::json!({
                "providers": [
                    {"id":"ghostpub","base_url":base_url,
                     "models":[{"id":"m1"}]}
                ],
                "daily_free_chain": ["catpub/m1"]
            }),
        )
        .await;
        assert!(
            registry.provider("catpub").is_some() && registry.provider("otherpub").is_some(),
            "rejected legacy base_url {base_url:?} keeps last-good"
        );
        assert!(registry.provider("ghostpub").is_none());
    }

    // providers_catalog reduced to qualifying-terms
    // entries with a rejected/absent/blank base_url
    // beside usable providers: kept.
    for base_url in [Some("https://192.168.1.1/v1"), Some(""), Some("   "), None] {
        let mut entry = catalog_entry("ghostcat", "truly_free", false, "openai_compat");
        match base_url {
            Some(url) => entry["base_url"] = serde_json::json!(url),
            None => {
                entry.as_object_mut().expect("object").remove("base_url");
            }
        }
        sync_feed(
            &registry,
            &mut tracked,
            serde_json::json!({
                "providers": usable_providers,
                "providers_catalog": [entry],
                "daily_free_chain": ["catpub/m1"]
            }),
        )
        .await;
        assert!(
            registry.provider("freeprov").is_some() && registry.provider("freeprov2").is_some(),
            "qualifying catalog base_url {base_url:?} keeps last-good"
        );
    }

    // Keyless collection reduced to a rejected new
    // endpoint beside usable providers: kept.
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": usable_providers,
            "keyless_endpoints": [
                {"name":"Ghost API","base_url":"https://[fe80::1]/v1",
                 "models":["ghost-model"]}
            ],
            "daily_free_chain": ["catpub/m1"]
        }),
    )
    .await;
    assert!(
        registry.provider("radar-free-api").is_some()
            && registry.provider("radar-other-api").is_some(),
        "rejected keyless base_url keeps last-good"
    );

    // Duplicate shadowing: the first entry wins at
    // registration, so it wins the stated judgment. A
    // model-less or rejected first entry beside a
    // usable twin states nothing.
    for providers in [
        serde_json::json!([
            {"id":"ghostpub",
             "base_url":"https://93.184.216.12/v1/chat/completions",
             "models":[]},
            {"id":"ghostpub",
             "base_url":"https://93.184.216.12/v1/chat/completions",
             "models":[{"id":"m1"}]}
        ]),
        serde_json::json!([
            {"id":"ghostpub","base_url":"https://127.0.0.1/v1",
             "models":[{"id":"m1"}]},
            {"id":"ghostpub",
             "base_url":"https://93.184.216.12/v1/chat/completions",
             "models":[{"id":"m1"}]}
        ]),
    ] {
        sync_feed(
            &registry,
            &mut tracked,
            serde_json::json!({
                "providers": providers,
                "daily_free_chain": ["catpub/m1"]
            }),
        )
        .await;
        assert!(
            registry.provider("catpub").is_some(),
            "shadowed usable twin states nothing"
        );
        assert!(registry.provider("ghostpub").is_none());
    }
    let mut shadow = catalog_entry("ghostcat", "truly_free", false, "openai_compat");
    shadow["base_url"] = serde_json::json!("https://10.0.0.2/v1");
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": usable_providers,
            "providers_catalog": [
                shadow,
                catalog_entry("ghostcat", "truly_free", false, "openai_compat")
            ],
            "daily_free_chain": ["catpub/m1"]
        }),
    )
    .await;
    assert!(
        registry.provider("freeprov").is_some(),
        "shadowed qualifying twin states nothing"
    );

    // A rejected entry beside a usable sibling is a
    // real shrink: still delists.
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"ghostpub","base_url":"https://127.0.0.1/v1",
                 "models":[{"id":"m1"}]},
                {"id":"otherpub",
                 "base_url":"https://93.184.216.11/v1/chat/completions",
                 "models":[{"id":"m1"}]}
            ],
            "daily_free_chain": ["otherpub/m1"]
        }),
    )
    .await;
    assert!(
        registry.provider("catpub").is_none(),
        "usable sibling shrink still delists"
    );
    assert!(registry.provider("otherpub").is_some());

    // Non-qualifying terms are stated shrink even as
    // the only catalog entry, and even with a rejected
    // base_url: the terms change deregisters its own
    // anonymous route and delists the collection's
    // other last-good registration.
    sync_feed(&registry, &mut tracked, seed.clone()).await;
    assert!(registry.provider("freeprov2").is_some());
    let mut paid = catalog_entry("freeprov", "credits_only", true, "openai_compat");
    paid["base_url"] = serde_json::json!("https://10.0.0.3/v1");
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": usable_providers,
            "providers_catalog": [paid],
            "daily_free_chain": ["catpub/m1"]
        }),
    )
    .await;
    assert!(
        registry.provider("freeprov").is_none() && registry.provider("freeprov2").is_none(),
        "non-qualifying terms stated shrink delists"
    );

    // Operator-disabled is stated shrink: the feed
    // stating only the disabled id still delists the
    // collection's other last-good registration.
    sync_feed(&registry, &mut tracked, seed).await;
    assert!(registry.provider("otherpub").is_some());
    registry.set_provider_disabled("catpub", true);
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"catpub",
                 "base_url":"https://93.184.216.10/v1/chat/completions",
                 "models":[{"id":"m1"}]}
            ],
            "daily_free_chain": ["otherpub/m1"]
        }),
    )
    .await;
    assert!(registry.provider("catpub").is_none(), "disabled stays off");
    assert!(
        registry.provider("otherpub").is_none(),
        "disabled-only feed is stated shrink"
    );
}

#[tokio::test]
async fn ends_in_number_and_control_hosts_state_nothing_wave176() {
    // Wave 176 batch B: the wave-174 unregistrable
    // shape, two host spellings over. A host ending
    // in a number is an IPv4 address to the WHATWG
    // parser or it is nothing: "93.184.216.10.5",
    // "example.123", "example.0x10", and the
    // fullwidth-digit spelling (IDNA maps it to
    // ASCII digits) are unparseable, and a host
    // carrying a C0/C1 control, DEL, or bidi format
    // character (raw or percent-decoded) is an IDNA
    // error. The Router already stated such entries
    // nothing; the deploy mirror/watchdog byte judges
    // read them as plain domains, so a publish
    // reduced to them passed there, served, and
    // overwrote the last-good bytes the Router could
    // never apply (plant). Both judges now reject
    // the same spellings; this pins the Router side
    // so widening either judge reopens the poison
    // loudly. A double trailing dot is a domain
    // again in WHATWG ("example.123.." parses) and
    // stays stated, pinned below.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"catpub",
                 "base_url":"https://93.184.216.10/v1/chat/completions",
                 "models":[{"id":"m1"}]},
                {"id":"otherpub",
                 "base_url":"https://93.184.216.11/v1/chat/completions",
                 "models":[{"id":"m1"}]}
            ],
            "daily_free_chain": ["catpub/m1"]
        }),
    )
    .await;
    assert!(registry.provider("catpub").is_some());

    for base_url in [
        "https://93.184.216.10.5/v1/chat/completions",
        "https://example.123/v1/chat/completions",
        "https://example.0x10/v1/chat/completions",
        "https://example.\u{ff11}\u{ff12}\u{ff13}/v1/chat/completions",
        "https://api\u{1}.example.com/v1/chat/completions",
        "https://api\u{7f}.example.com/v1/chat/completions",
        "https://api\u{202e}.example.com/v1/chat/completions",
        "https://%01api.example.com/v1/chat/completions",
    ] {
        sync_feed(
            &registry,
            &mut tracked,
            serde_json::json!({
                "providers": [
                    {"id":"ghostpub","base_url":base_url,
                     "models":[{"id":"m1"}]}
                ],
                "daily_free_chain": ["catpub/m1"]
            }),
        )
        .await;
        assert!(
            registry.provider("catpub").is_some() && registry.provider("otherpub").is_some(),
            "unparseable-host base_url {base_url:?} keeps last-good"
        );
        assert!(registry.provider("ghostpub").is_none());
    }

    // Whole feed reduced to such entries: states
    // nothing, errors for fast-retry, last-good
    // stands.
    let feed = serde_json::json!({
        "providers": [
            {"id":"ghostpub",
             "base_url":"https://93.184.216.10.5/v1/chat/completions",
             "models":[{"id":"m1"}]}
        ],
        "keyless_endpoints": [
            {"name":"Ghost API","base_url":"https://example.123/v1",
             "models":["ghost-model"]}
        ]
    })
    .to_string();
    let mock = MockUpstream::json(200, "OK", &feed).await;
    assert!(
        sync_remote_catalog(
            &reqwest::Client::new(),
            &registry,
            &mock.url(),
            &mut tracked
        )
        .await
        .is_err(),
        "ends-in-a-number-only feed states nothing"
    );
    assert!(registry.provider("catpub").is_some(), "last-good kept");
}

#[tokio::test]
async fn idna_mapped_and_invalid_punycode_hosts_state_nothing_wave177() {
    // Wave 177 batch B: the wave-176 host shape, one
    // IDNA mapping over. The WHATWG/IDNA parser maps
    // a fullwidth or circled spelling of localhost
    // (and of a numeric host) onto the blocked name
    // itself, and rejects an invalid punycode label,
    // a combining-mark-initial label, a ZWJ-carrying
    // label, and a private-use label outright. The
    // Router already stated such entries nothing;
    // the deploy mirror/watchdog byte judges read
    // them as plain domains, so a publish reduced to
    // them passed there, served, and overwrote the
    // last-good bytes the Router could never apply
    // (plant, 17 spellings). Both judges now
    // normalize each label through IDNA and validate
    // punycode round-trips; valid unicode/punycode
    // hosts still pass there (plant). This pins the
    // Router side so widening either judge reopens
    // the poison loudly.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"catpub",
                 "base_url":"https://93.184.216.34/v1/chat/completions",
                 "models":[{"id":"m1"}]},
                {"id":"otherpub",
                 "base_url":"https://93.184.216.35/v1/chat/completions",
                 "models":[{"id":"m1"}]}
            ],
            "daily_free_chain": ["catpub/m1"]
        }),
    )
    .await;
    assert!(registry.provider("catpub").is_some());

    for base_url in [
        // Fullwidth / circled localhost, mapped onto
        // the blocked name (double trailing dot too:
        // the mapped host still ends in localhost).
        "https://\u{ff4c}\u{ff4f}\u{ff43}\u{ff41}\u{ff4c}\u{ff48}\u{ff4f}\u{ff53}\u{ff54}/v1/chat/completions",
        "https://\u{24db}\u{24de}\u{24d2}\u{24d0}\u{24db}\u{24d7}\u{24de}\u{24e2}\u{24e3}/v1/chat/completions",
        "https://foo.\u{ff4c}\u{ff4f}\u{ff43}\u{ff41}\u{ff4c}\u{ff48}\u{ff4f}\u{ff53}\u{ff54}/v1/chat/completions",
        "https://\u{ff4c}\u{ff4f}\u{ff43}\u{ff41}\u{ff4c}\u{ff48}\u{ff4f}\u{ff53}\u{ff54}../v1/chat/completions",
        // IDNA-mapped numeric hosts: fullwidth 0x7f
        // is 0.0.0.127, a circled-digit last label
        // ends in a number.
        "https://\u{ff10}\u{ff58}\u{ff17}\u{ff46}/v1/chat/completions",
        "https://example.\u{2460}\u{2461}\u{2462}/v1/chat/completions",
        // Invalid punycode, ASCII and fullwidth.
        "https://xn--.com/v1/chat/completions",
        "https://xn--a.com/v1/chat/completions",
        "https://xn--n3h-.com/v1/chat/completions",
        "https://\u{ff58}\u{ff4e}--\u{ff41}.com/v1/chat/completions",
        // Combining-mark-initial, ZWJ-carrying, and
        // private-use labels are IDNA errors.
        "https://\u{301}example.com/v1/chat/completions",
        "https://exa\u{200d}mple.com/v1/chat/completions",
        "https://\u{e000}.example.com/v1/chat/completions",
    ] {
        sync_feed(
            &registry,
            &mut tracked,
            serde_json::json!({
                "providers": [
                    {"id":"ghostpub","base_url":base_url,
                     "models":[{"id":"m1"}]}
                ],
                "daily_free_chain": ["catpub/m1"]
            }),
        )
        .await;
        assert!(
            registry.provider("catpub").is_some() && registry.provider("otherpub").is_some(),
            "IDNA-mapped/invalid base_url {base_url:?} keeps last-good"
        );
        assert!(registry.provider("ghostpub").is_none());
    }

    // Whole feed reduced to such entries: states
    // nothing, errors for fast-retry, last-good
    // stands.
    let feed = serde_json::json!({
        "providers": [
            {"id":"ghostpub",
             "base_url":"https://\u{ff4c}\u{ff4f}\u{ff43}\u{ff41}\u{ff4c}\u{ff48}\u{ff4f}\u{ff53}\u{ff54}/v1/chat/completions",
             "models":[{"id":"m1"}]}
        ],
        "keyless_endpoints": [
            {"name":"Ghost API","base_url":"https://xn--a.com/v1",
             "models":["ghost-model"]}
        ]
    })
    .to_string();
    let mock = MockUpstream::json(200, "OK", &feed).await;
    assert!(
        sync_remote_catalog(
            &reqwest::Client::new(),
            &registry,
            &mock.url(),
            &mut tracked
        )
        .await
        .is_err(),
        "IDNA-mapped/invalid-host-only feed states nothing"
    );
    assert!(registry.provider("catpub").is_some(), "last-good kept");
}

#[tokio::test]
async fn authority_spellings_state_nothing_wave178() {
    // Wave 178 batch B: the wave-177 host shape, one
    // authority part over. The WHATWG parser rejects a
    // non-ASCII digit port (fullwidth/Arabic-Indic
    // digits Python's isdigit/int read as a number), a
    // bracketed non-IPv6 host (public IPv4, domain,
    // vFuture, percent-encoded bracket colon), and a
    // percent left in the host after one decode, yet
    // the deploy mirror/watchdog byte judges read all
    // of them as stated, so a publish reduced to such
    // entries passed there, served, and overwrote the
    // last-good bytes the Router could never apply
    // (plant). A superscript or 5000-digit port and a
    // 5000-digit numeric timestamp string crashed the
    // byte judges outright (Python int() digit limit):
    // the mirror dropped the request without answering
    // its standing last-good, and a valid
    // huge-leading-zero port froze in the watchdog.
    // Both judges now bound the port as ASCII digits,
    // require a bracketed IPv6 literal as written,
    // reject a leftover percent, and state no
    // watermark for an over-long numeric timestamp.
    // This pins the Router side so widening either
    // judge reopens the poison loudly.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"catpub",
                 "base_url":"https://93.184.216.34/v1/chat/completions",
                 "models":[{"id":"m1"}]},
                {"id":"otherpub",
                 "base_url":"https://93.184.216.35/v1/chat/completions",
                 "models":[{"id":"m1"}]}
            ],
            "daily_free_chain": ["catpub/m1"]
        }),
    )
    .await;
    assert!(registry.provider("catpub").is_some());

    let huge_port = format!("https://example.com:{}/v1", "9".repeat(5000));
    for base_url in [
        "https://example.com:\u{ff18}\u{ff10}/v1".to_string(),
        "https://example.com:\u{660}\u{668}\u{660}/v1".to_string(),
        "https://example.com:\u{b2}/v1".to_string(),
        huge_port,
        "https://[93.184.216.34]/v1".to_string(),
        "https://[example.com]/v1".to_string(),
        "https://[v1.fe80]/v1".to_string(),
        "https://[%3a%3affff:5db8:d822]/v1".to_string(),
        "https://example%2563om/v1".to_string(),
    ] {
        sync_feed(
            &registry,
            &mut tracked,
            serde_json::json!({
                "providers": [
                    {"id":"ghostpub","base_url":base_url,
                     "models":[{"id":"m1"}]}
                ],
                "daily_free_chain": ["catpub/m1"]
            }),
        )
        .await;
        assert!(
            registry.provider("catpub").is_some() && registry.provider("otherpub").is_some(),
            "authority-spelling base_url {base_url:?} keeps last-good"
        );
        assert!(registry.provider("ghostpub").is_none());
    }

    // The valid twin the byte judges used to crash
    // on: a huge-leading-zero port parses here and
    // registers, beside a huge numeric timestamp
    // string stating no watermark.
    let leading_zero = format!(
        "https://93.184.216.36:{}80/v1/chat/completions",
        "0".repeat(5000)
    );
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "generated_at": "9".repeat(5000),
            "providers": [
                {"id":"catpub",
                 "base_url":"https://93.184.216.34/v1/chat/completions",
                 "models":[{"id":"m1"}]},
                {"id":"zeropub","base_url":leading_zero,
                 "models":[{"id":"m1"}]}
            ],
            "daily_free_chain": ["catpub/m1"]
        }),
    )
    .await;
    assert!(
        registry.provider("zeropub").is_some(),
        "huge-leading-zero port registers"
    );

    // Whole feed reduced to such entries: states
    // nothing, errors for fast-retry, last-good
    // stands.
    let feed = serde_json::json!({
        "providers": [
            {"id":"ghostpub",
             "base_url":"https://[93.184.216.34]/v1",
             "models":[{"id":"m1"}]}
        ],
        "keyless_endpoints": [
            {"name":"Ghost API",
             "base_url":"https://example.com:\u{ff18}\u{ff10}/v1",
             "models":["ghost-model"]}
        ]
    })
    .to_string();
    let mock = MockUpstream::json(200, "OK", &feed).await;
    assert!(
        sync_remote_catalog(
            &reqwest::Client::new(),
            &registry,
            &mock.url(),
            &mut tracked
        )
        .await
        .is_err(),
        "authority-spelling-only feed states nothing"
    );
    assert!(registry.provider("catpub").is_some(), "last-good kept");
}

#[tokio::test]
async fn idna_codec_wider_spellings_wave179() {
    // Wave 179 batch B: Python's IDNA2003 codec is
    // wider than the UTS46 parser here - an
    // Arabic-Indic/Hanifi digit label (bidi class
    // AN, raw or punycode-spelled), a dot-lookalike
    // nameprep maps onto a literal dot inside the
    // label, a format/unassigned character the codec
    // punycodes, and an RTL label beside a
    // digit/sign-starting label (the UTS46
    // cross-label bidi rule) all read as plain
    // domains to the deploy mirror/watchdog byte
    // judges while this parser rejects every one, so
    // a publish reduced to them overwrote the
    // last-good bytes (plant). Both judges now
    // screen label and decoded-punycode characters,
    // reject a normalized label carrying a dot, and
    // judge the cross-label rule. The safe-direction
    // residuals closed the other way in the same
    // wave: empty port, empty userinfo, numeric
    // double-trailing-dot domain, and ZWJ/ZWNJ in
    // virama/Arabic-letter context pass the byte
    // judges exactly as they parse here; only a
    // canonical dotted quad before a double dot
    // still states nothing, because the blocked
    // check strips the dots and parses the address.
    // This pins the Router side so widening either
    // judge reopens the poison loudly.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"catpub",
                 "base_url":"https://93.184.216.34/v1/chat/completions",
                 "models":[{"id":"m1"}]},
                {"id":"otherpub",
                 "base_url":"https://93.184.216.35/v1/chat/completions",
                 "models":[{"id":"m1"}]}
            ],
            "daily_free_chain": ["catpub/m1"]
        }),
    )
    .await;
    assert!(registry.provider("catpub").is_some());

    for base_url in [
        "https://example.\u{661}\u{662}\u{663}/v1",
        "https://a\u{661}b.com/v1",
        "https://example.\u{10d30}\u{10d31}/v1",
        "https://xn--9hbcd.com/v1",
        "https://example\u{2024}com/v1",
        "https://localhost\u{2024}com/v1",
        "https://exam\u{61c}ple.com/v1",
        "https://exam\u{378}ple.com/v1",
        "https://xn--example-37e.com/v1",
        "https://\u{5d0}\u{5d1}\u{5d2}.123.com/v1",
        "https://1a.\u{5d0}\u{5d1}\u{5d2}.com/v1",
        "https://\u{5d0}\u{5d1}\u{5d2}.-example.com/v1",
        "https://xn--4dbcd.123.com/v1",
        "https://127.0.0.1../v1",
    ] {
        sync_feed(
            &registry,
            &mut tracked,
            serde_json::json!({
                "providers": [
                    {"id":"ghostpub","base_url":base_url,
                     "models":[{"id":"m1"}]}
                ],
                "daily_free_chain": ["catpub/m1"]
            }),
        )
        .await;
        assert!(
            registry.provider("catpub").is_some() && registry.provider("otherpub").is_some(),
            "codec-wider base_url {base_url:?} keeps last-good"
        );
        assert!(registry.provider("ghostpub").is_none());
    }

    // Whole feed reduced to such entries: states
    // nothing, errors for fast-retry, last-good
    // stands.
    let feed = serde_json::json!({
        "providers": [
            {"id":"ghostpub",
             "base_url":"https://example.\u{661}\u{662}\u{663}/v1",
             "models":[{"id":"m1"}]}
        ],
        "keyless_endpoints": [
            {"name":"Ghost API",
             "base_url":"https://\u{5d0}\u{5d1}\u{5d2}.123.com/v1",
             "models":["ghost-model"]}
        ]
    })
    .to_string();
    let mock = MockUpstream::json(200, "OK", &feed).await;
    assert!(
        sync_remote_catalog(
            &reqwest::Client::new(),
            &registry,
            &mock.url(),
            &mut tracked
        )
        .await
        .is_err(),
        "codec-wider-only feed states nothing"
    );
    assert!(registry.provider("catpub").is_some(), "last-good kept");

    // The parity twins the byte judges used to
    // refuse: each registers here.
    for base_url in [
        "https://93.184.216.36:/v1/chat/completions",
        "https://@93.184.216.37/v1/chat/completions",
        "https://:@93.184.216.38/v1/chat/completions",
        "https://123../v1/chat/completions",
        "https://\u{645}\u{6cc}\u{200c}\u{62e}\u{648}\u{627}\u{647}\u{645}.com/v1/chat/completions",
        "https://\u{915}\u{94d}\u{200d}\u{937}.com/v1/chat/completions",
    ] {
        sync_feed(
            &registry,
            &mut tracked,
            serde_json::json!({
                "providers": [
                    {"id":"catpub",
                     "base_url":"https://93.184.216.34/v1/chat/completions",
                     "models":[{"id":"m1"}]},
                    {"id":"goodpub","base_url":base_url,
                     "models":[{"id":"m1"}]}
                ],
                "daily_free_chain": ["catpub/m1"]
            }),
        )
        .await;
        assert!(
            registry.provider("goodpub").is_some(),
            "parity base_url {base_url:?} registers"
        );
    }
}

#[tokio::test]
async fn bidi_table_and_mapped_separator_spellings_wave180() {
    // Wave 180 batch B: the deploy byte judges'
    // IDNA2003 codec carries Unicode 3.2-era bidi
    // tables, so an RTL letter from a script added
    // since inside an LTR label, an RTL label
    // ending in a sign, and a character mapped
    // onto a separator or percent read as plain
    // domains there while this UTS46 parser
    // rejects every one, raw or punycode-spelled,
    // so a publish reduced to them overwrote the
    // mirror/watchdog last-good bytes (plant, 46
    // red checks both judges; a 170,851-spelling
    // differential sweep against this parser
    // found 2,026 poison spellings). Both judges
    // now judge the bidi rule on the NFKC-mapped
    // label and screen mapped separators. The
    // digit-ending RTL residual closed the other
    // way: a Hebrew/Arabic label ending in a
    // digit or carrying AN registers here and
    // passes both judges now. This pins the
    // Router side so widening either judge
    // reopens the poison loudly.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"catpub",
                 "base_url":"https://93.184.216.34/v1/chat/completions",
                 "models":[{"id":"m1"}]},
                {"id":"otherpub",
                 "base_url":"https://93.184.216.35/v1/chat/completions",
                 "models":[{"id":"m1"}]}
            ],
            "daily_free_chain": ["catpub/m1"]
        }),
    )
    .await;
    assert!(registry.provider("catpub").is_some());

    for base_url in [
        "https://a\u{870}b.com/v1",
        "https://a\u{10800}b.com/v1",
        "https://\u{fbb2}ab.com/v1",
        "https://a\u{ff05}b.com/v1",
        "https://a\u{fe6a}b.com/v1",
        "https://a\u{fe12}b.com/v1",
        "https://a\u{fe13}b.com/v1",
        "https://a\u{fe19}b.com/v1",
        "https://a\u{1f100}b.com/v1",
        "https://a\u{2135}b.com/v1",
        "https://xn--ab-h8e.com/v1",
        "https://xn--ab-d82n.com/v1",
        "https://\u{10800}+.com/v1",
        "https://a\u{10800}1.com/v1",
    ] {
        sync_feed(
            &registry,
            &mut tracked,
            serde_json::json!({
                "providers": [
                    {"id":"ghostpub","base_url":base_url,
                     "models":[{"id":"m1"}]}
                ],
                "daily_free_chain": ["catpub/m1"]
            }),
        )
        .await;
        assert!(
            registry.provider("catpub").is_some() && registry.provider("otherpub").is_some(),
            "bidi/mapped base_url {base_url:?} keeps last-good"
        );
        assert!(registry.provider("ghostpub").is_none());
    }

    // Whole feed reduced to such entries: states
    // nothing, errors for fast-retry, last-good
    // stands.
    let feed = serde_json::json!({
        "providers": [
            {"id":"ghostpub",
             "base_url":"https://a\u{870}b.com/v1",
             "models":[{"id":"m1"}]}
        ],
        "keyless_endpoints": [
            {"name":"Ghost API",
             "base_url":"https://a\u{ff05}b.com/v1",
             "models":["ghost-model"]}
        ]
    })
    .to_string();
    let mock = MockUpstream::json(200, "OK", &feed).await;
    assert!(
        sync_remote_catalog(
            &reqwest::Client::new(),
            &registry,
            &mock.url(),
            &mut tracked
        )
        .await
        .is_err(),
        "bidi/mapped-only feed states nothing"
    );
    assert!(registry.provider("catpub").is_some(), "last-good kept");

    // The parity twins the byte judges used to
    // refuse: each registers here.
    for base_url in [
        "https://\u{5d0}\u{5d1}\u{5d2}1.com/v1/chat/completions",
        "https://\u{627}\u{628}\u{62c}123.com/v1/chat/completions",
        "https://\u{5d0}\u{661}.com/v1/chat/completions",
        "https://xn--1-zhcde.com/v1/chat/completions",
        "https://a\u{ff01}b.com/v1/chat/completions",
        "https://\u{2135}\u{5d0}.com/v1/chat/completions",
    ] {
        sync_feed(
            &registry,
            &mut tracked,
            serde_json::json!({
                "providers": [
                    {"id":"catpub",
                     "base_url":"https://93.184.216.34/v1/chat/completions",
                     "models":[{"id":"m1"}]},
                    {"id":"goodpub","base_url":base_url,
                     "models":[{"id":"m1"}]}
                ],
                "daily_free_chain": ["catpub/m1"]
            }),
        )
        .await;
        assert!(
            registry.provider("goodpub").is_some(),
            "parity base_url {base_url:?} registers"
        );
    }
}

#[tokio::test]
async fn provider_models_overlay_applies_to_catalog_owned_openrouter_wave175() {
    // Wave 175 batch B: the provider_models overlay
    // judged OpenRouter persistence before the
    // providers_catalog loop ran, so the
    // current-catalog-runtime and protected-catalog
    // arms of that judgment were dead: an openrouter
    // registration the catalog collection itself owns
    // (auto-registered under qualifying terms, then
    // refreshed or malformed-protected) never counted
    // as persistent, and the overlay specs (context,
    // tools, tier, free claim) never landed on it, on
    // the registering sync or any later one. The
    // daily-free candidates still named its models,
    // resolving only through passthrough with unknown
    // metadata. A legacy-owned or file openrouter
    // overlaid fine, so the hole was exactly the
    // catalog-owned shape.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    let feed = |context: u64| {
        serde_json::json!({
            "providers_catalog": [
                catalog_entry("openrouter", "truly_free", false, "openai_compat")
            ],
            "provider_models": [
                {"id":"vendor/free:free","context_length":context,
                 "supports_tools":true}
            ]
        })
    };
    sync_feed(&registry, &mut tracked, feed(64000)).await;
    let provider = registry.provider("openrouter").expect("registered");
    let overlay = provider
        .models
        .iter()
        .find(|m| m.id == "vendor/free:free")
        .expect("provider_models overlay lands on the registering sync");
    assert_eq!(overlay.context, Some(64000));
    assert_eq!(overlay.supports_tools, Some(true));

    // Refresh sync: the overlay tracks the stated
    // metadata instead of dropping with the reset
    // provider_models contribution.
    sync_feed(&registry, &mut tracked, feed(32000)).await;
    let provider = registry.provider("openrouter").expect("still registered");
    assert_eq!(
        provider
            .models
            .iter()
            .find(|m| m.id == "vendor/free:free")
            .and_then(|m| m.context),
        Some(32000),
        "overlay refreshes on a catalog-owned openrouter"
    );

    // A malformed providers_catalog entry protects
    // the registration; the overlay still applies
    // beside that protection.
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers_catalog": [
                {"provider_id":"openrouter","models":"bogus"}
            ],
            "provider_models": [
                {"id":"vendor/free:free","context_length":16000,
                 "supports_tools":true}
            ]
        }),
    )
    .await;
    let provider = registry.provider("openrouter").expect("protected");
    assert_eq!(
        provider
            .models
            .iter()
            .find(|m| m.id == "vendor/free:free")
            .and_then(|m| m.context),
        Some(16000),
        "overlay applies beside malformed-entry protection"
    );

    // A terms change still deregisters the anonymous
    // route: the overlay mention must not protect a
    // catalog-owned registration its own collection
    // no longer qualifies.
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers_catalog": [
                catalog_entry("openrouter", "truly_free", true, "openai_compat")
            ],
            "provider_models": [
                {"id":"vendor/free:free","context_length":16000,
                 "supports_tools":true}
            ]
        }),
    )
    .await;
    assert!(
        registry.provider("openrouter").is_none(),
        "terms change deregisters despite provider_models"
    );
}

#[tokio::test]
async fn disabled_runtime_provider_is_not_reregistered_by_catalog_refresh() {
    // M-4: an operator-disabled runtime provider (enabled:false —
    // deregistered, disable remembered) must stay deregistered
    // when a later catalog feed lists the same id in every
    // collection that could register it.
    let registry = empty_registry();
    registry.set_provider_disabled("freeprov", true);
    registry.set_provider_disabled("catpub", true);
    registry.set_provider_disabled("radar-free-api", true);
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"catpub","base_url":"https://93.184.216.10/v1/chat/completions",
                 "models":[{"id":"m1"}]}
            ],
            "providers_catalog": [
                catalog_entry("freeprov", "truly_free", false, "openai_compat")
            ],
            "keyless_endpoints": [
                {"name":"Free API","base_url":"https://93.184.216.28/v1","models":["free-model"]}
            ],
            "daily_free_chain": ["catpub/m1", "freeprov/model-a", "radar-free-api/free-model"]
        }),
    )
    .await;
    for id in ["catpub", "freeprov", "radar-free-api"] {
        assert!(
            registry.provider(id).is_none(),
            "{id} stays deregistered while disabled"
        );
        assert!(!tracked.contains(id), "{id} not catalog-owned");
    }
    assert!(
        registry.combo("daily-free").is_none(),
        "disabled providers contribute no daily-free members"
    );

    // Re-enabling frees the id: the next refresh registers it.
    registry.set_provider_disabled("freeprov", false);
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers_catalog": [
                catalog_entry("freeprov", "truly_free", false, "openai_compat")
            ]
        }),
    )
    .await;
    assert!(
        registry.provider("freeprov").is_some(),
        "re-enabled id registers on refresh"
    );
}

#[tokio::test]
async fn catalog_sync_panic_is_contained_as_sync_error() {
    // M-2: there is no in-flight flag — the serve loop is one
    // sequential spawned task — so a panic in a sync used to
    // unwind that task and catalog sync silently stopped for the
    // life of the process. Containment converts it to the `Err`
    // the loop already logs and retries from.
    let err = crate::catalog::contain_sync_panic(async {
        panic!("boom in reconcile");
        #[allow(unreachable_code)]
        Ok::<usize, String>(0)
    })
    .await
    .expect_err("panic becomes a sync error, not an unwind");
    assert!(err.contains("panicked"), "{err}");
    assert!(err.contains("boom in reconcile"), "{err}");

    // Ordinary results pass through untouched, and a later sync
    // still runs (the loop is alive).
    let ok = crate::catalog::contain_sync_panic(async { Ok::<usize, String>(7) })
        .await
        .expect("success passes through");
    assert_eq!(ok, 7);
    let err = crate::catalog::contain_sync_panic(async {
        Err::<usize, String>("fetch failed".to_string())
    })
    .await
    .expect_err("ordinary error passes through");
    assert_eq!(err, "fetch failed");
}

#[tokio::test]
async fn one_malformed_entry_does_not_poison_the_sync() {
    let feed = serde_json::json!({
        "providers": [
            {"id":"bad","models":[]},
            {"id":"good","base_url":"https://93.184.216.14/v1/chat/completions",
             "models":[{"id":"m1"}]}
        ],
        "daily_free_chain": ["good/m1"]
    })
    .to_string();
    let mock = MockUpstream::json(200, "OK", &feed).await;
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_remote_catalog(
        &reqwest::Client::new(),
        &registry,
        &mock.url(),
        &mut tracked,
    )
    .await
    .expect("sync ok");
    assert!(
        registry.provider("good").is_some(),
        "the good entry must still register"
    );
    assert!(registry.provider("bad").is_none());
}

#[tokio::test]
async fn duplicate_models_and_providers_are_deduped() {
    let feed = serde_json::json!({
        "providers": [
            {"id":"dup","base_url":"https://93.184.216.12/v1/chat/completions",
             "models":[{"id":"m"},{"id":"m"},{"id":"n"}]},
            {"id":"dup","base_url":"https://93.184.216.12/v1/chat/completions",
             "models":[{"id":"other"}]}
        ],
        "daily_free_chain": []
    })
    .to_string();
    let mock = MockUpstream::json(200, "OK", &feed).await;
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_remote_catalog(
        &reqwest::Client::new(),
        &registry,
        &mock.url(),
        &mut tracked,
    )
    .await
    .expect("sync ok");
    let p = registry.provider("dup").expect("dup registered");
    let ids: Vec<&str> = p.models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, vec!["m", "n"], "duplicate model ids must collapse");
}

#[tokio::test]
async fn keyless_slug_collision_keeps_both_endpoints() {
    let feed = serde_json::json!({
        "keyless_endpoints": [
            {"name":"Foo Bar","base_url":"https://93.184.216.27/v1","models":["a"]},
            {"name":"Foo-Bar","base_url":"https://93.184.216.20/v1","models":["b"]}
        ],
        "daily_free_chain": []
    })
    .to_string();
    let mock = MockUpstream::json(200, "OK", &feed).await;
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_remote_catalog(
        &reqwest::Client::new(),
        &registry,
        &mock.url(),
        &mut tracked,
    )
    .await
    .expect("sync ok");
    assert!(
        registry.provider("radar-foo-bar").is_some(),
        "one endpoint keeps the plain slug"
    );
    assert!(
        registry.provider("radar-foo-bar-2").is_some(),
        "colliding endpoint is suffixed instead of overwriting"
    );
    let models = |id: &str| {
        registry
            .provider(id)
            .map(|p| p.models.iter().map(|m| m.id.clone()).collect::<Vec<_>>())
            .unwrap_or_default()
    };
    // Sorted (slug, base_url, name) assignment, not feed order:
    // the .20 endpoint holds the bare id even listed second.
    assert!(models("radar-foo-bar").contains(&"b".to_string()));
    assert!(models("radar-foo-bar-2").contains(&"a".to_string()));
}

#[tokio::test]
async fn keyless_slug_collision_ids_survive_feed_reorder() {
    // Ordinal suffixes assigned in feed order renumber on reorder,
    // silently retargeting combos/aliases naming radar-{slug} vs
    // radar-{slug}-2. Assignment is sorted by (slug, base_url,
    // name): the .20 endpoint holds the bare id either way.
    let first = serde_json::json!({
        "keyless_endpoints": [
            {"name":"Foo Bar","base_url":"https://93.184.216.27/v1","models":["a"]},
            {"name":"Foo-Bar","base_url":"https://93.184.216.20/v1","models":["b"]}
        ],
        "daily_free_chain": []
    })
    .to_string();
    let second = serde_json::json!({
        "keyless_endpoints": [
            {"name":"Foo-Bar","base_url":"https://93.184.216.20/v1","models":["b"]},
            {"name":"Foo Bar","base_url":"https://93.184.216.27/v1","models":["a"]}
        ],
        "daily_free_chain": []
    })
    .to_string();
    let mock =
        MockUpstream::sequence(vec![Reply::Json(200, first), Reply::Json(200, second)]).await;
    let client = reqwest::Client::new();
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    let models = |registry: &Registry, id: &str| {
        registry
            .provider(id)
            .map(|p| p.models.iter().map(|m| m.id.clone()).collect::<Vec<_>>())
            .unwrap_or_default()
    };

    sync_remote_catalog(&client, &registry, &mock.url(), &mut tracked)
        .await
        .expect("first sync");
    assert_eq!(models(&registry, "radar-foo-bar"), vec!["b".to_string()]);
    assert_eq!(models(&registry, "radar-foo-bar-2"), vec!["a".to_string()]);

    sync_remote_catalog(&client, &registry, &mock.url(), &mut tracked)
        .await
        .expect("reordered sync");
    assert_eq!(
        models(&registry, "radar-foo-bar"),
        vec!["b".to_string()],
        "feed reorder must not renumber colliding keyless ids"
    );
    assert_eq!(models(&registry, "radar-foo-bar-2"), vec!["a".to_string()]);
}

#[tokio::test]
async fn skipped_keyless_endpoint_still_reserves_its_slug_id() {
    // A skipped (here: model-less) colliding endpoint must still
    // reserve its assigned id; otherwise the surviving endpoint
    // takes the bare id one sync and the suffixed id the next,
    // when the skipped endpoint becomes valid.
    let first = serde_json::json!({
        "keyless_endpoints": [
            {"name":"Foo Bar","base_url":"https://93.184.216.27/v1","models":[]},
            {"name":"Foo-Bar","base_url":"https://93.184.216.20/v1","models":["b"]}
        ],
        "daily_free_chain": []
    })
    .to_string();
    let second = serde_json::json!({
        "keyless_endpoints": [
            {"name":"Foo Bar","base_url":"https://93.184.216.27/v1","models":["a"]},
            {"name":"Foo-Bar","base_url":"https://93.184.216.20/v1","models":["b"]}
        ],
        "daily_free_chain": []
    })
    .to_string();
    let mock =
        MockUpstream::sequence(vec![Reply::Json(200, first), Reply::Json(200, second)]).await;
    let client = reqwest::Client::new();
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    let models = |registry: &Registry, id: &str| {
        registry
            .provider(id)
            .map(|p| p.models.iter().map(|m| m.id.clone()).collect::<Vec<_>>())
            .unwrap_or_default()
    };

    sync_remote_catalog(&client, &registry, &mock.url(), &mut tracked)
        .await
        .expect("first sync");
    assert_eq!(models(&registry, "radar-foo-bar"), vec!["b".to_string()]);

    sync_remote_catalog(&client, &registry, &mock.url(), &mut tracked)
        .await
        .expect("second sync");
    assert_eq!(
        models(&registry, "radar-foo-bar"),
        vec!["b".to_string()],
        "endpoint becoming valid must not renumber its colliding sibling"
    );
    assert_eq!(models(&registry, "radar-foo-bar-2"), vec!["a".to_string()]);
}

#[tokio::test]
async fn keyless_survivor_keeps_id_when_bare_sibling_leaves() {
    // Sorted assignment alone renumbered the survivor: with
    // both endpoints present the .27 endpoint is
    // radar-foo-bar-2; when the bare-id .20 endpoint leaves
    // the feed it became radar-foo-bar, silently retargeting
    // combos/aliases. Tracked assignments keep it on -2, an
    // absent collection retains the map, and the sibling's
    // return reclaims the bare id.
    let both = serde_json::json!({
        "keyless_endpoints": [
            {"name":"Foo Bar","base_url":"https://93.184.216.27/v1","models":["a"]},
            {"name":"Foo-Bar","base_url":"https://93.184.216.20/v1","models":["b"]}
        ],
        "daily_free_chain": []
    })
    .to_string();
    let survivor_only = serde_json::json!({
        "keyless_endpoints": [
            {"name":"Foo Bar","base_url":"https://93.184.216.27/v1","models":["a"]}
        ],
        "daily_free_chain": []
    })
    .to_string();
    // Keyless collection absent entirely: assignments retained.
    let absent = serde_json::json!({ "daily_free_chain": ["nowhere/model"] }).to_string();
    let mock = MockUpstream::sequence(vec![
        Reply::Json(200, both.clone()),
        Reply::Json(200, survivor_only.clone()),
        Reply::Json(200, absent),
        Reply::Json(200, survivor_only),
        Reply::Json(200, both),
    ])
    .await;
    let client = reqwest::Client::new();
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    let models = |registry: &Registry, id: &str| {
        registry
            .provider(id)
            .map(|p| p.models.iter().map(|m| m.id.clone()).collect::<Vec<_>>())
            .unwrap_or_default()
    };

    sync_remote_catalog(&client, &registry, &mock.url(), &mut tracked)
        .await
        .expect("both sync");
    assert_eq!(models(&registry, "radar-foo-bar"), vec!["b".to_string()]);
    assert_eq!(models(&registry, "radar-foo-bar-2"), vec!["a".to_string()]);

    sync_remote_catalog(&client, &registry, &mock.url(), &mut tracked)
        .await
        .expect("survivor sync");
    assert_eq!(
        models(&registry, "radar-foo-bar-2"),
        vec!["a".to_string()],
        "survivor must not renumber to the bare id"
    );
    assert!(
        registry.provider("radar-foo-bar").is_none(),
        "departed sibling deregistered, bare id left vacant"
    );

    sync_remote_catalog(&client, &registry, &mock.url(), &mut tracked)
        .await
        .expect("absent-collection sync");
    sync_remote_catalog(&client, &registry, &mock.url(), &mut tracked)
        .await
        .expect("survivor again sync");
    assert_eq!(
        models(&registry, "radar-foo-bar-2"),
        vec!["a".to_string()],
        "absent collection retains assignments"
    );

    sync_remote_catalog(&client, &registry, &mock.url(), &mut tracked)
        .await
        .expect("sibling returns sync");
    assert_eq!(models(&registry, "radar-foo-bar"), vec!["b".to_string()]);
    assert_eq!(models(&registry, "radar-foo-bar-2"), vec!["a".to_string()]);
}

#[tokio::test]
async fn malformed_colliding_keyless_endpoint_keeps_suffixed_registration() {
    // Malformed != delisting, including for the suffixed member
    // of a slug collision: protection used to reconstruct only
    // the bare radar-{slug} id, so stale cleanup deregistered
    // radar-{slug}-2 when its entry turned malformed.
    let first = serde_json::json!({
        "keyless_endpoints": [
            {"name":"Foo Bar","base_url":"https://93.184.216.27/v1","models":["a"]},
            {"name":"Foo-Bar","base_url":"https://93.184.216.20/v1","models":["b"]}
        ],
        "daily_free_chain": []
    })
    .to_string();
    // Foo Bar (the -2 holder under sorted assignment) malformed:
    // base_url is not a string, so the entry fails to parse but
    // its name is readable.
    let second = serde_json::json!({
        "keyless_endpoints": [
            {"name":"Foo Bar","base_url":123,"models":["a"]},
            {"name":"Foo-Bar","base_url":"https://93.184.216.20/v1","models":["b"]}
        ],
        "daily_free_chain": []
    })
    .to_string();
    let mock =
        MockUpstream::sequence(vec![Reply::Json(200, first), Reply::Json(200, second)]).await;
    let client = reqwest::Client::new();
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();

    sync_remote_catalog(&client, &registry, &mock.url(), &mut tracked)
        .await
        .expect("first sync");
    assert!(registry.provider("radar-foo-bar-2").is_some());

    sync_remote_catalog(&client, &registry, &mock.url(), &mut tracked)
        .await
        .expect("malformed sync");
    let suffixed = registry
        .provider("radar-foo-bar-2")
        .expect("malformed colliding endpoint must keep its -2 registration");
    assert_eq!(
        suffixed
            .models
            .iter()
            .map(|m| m.id.clone())
            .collect::<Vec<_>>(),
        vec!["a".to_string()]
    );
    assert!(tracked.contains("radar-foo-bar-2"));
}

#[tokio::test]
async fn stale_providers_and_empty_chain_are_removed() {
    // Cleanup is authorized by a present collection shrinking to
    // a non-empty set. (Shrinking to a wholly empty feed keeps
    // last-good instead — see
    // empty_provider_set_keeps_last_good_until_feed_recovers.)
    let first = serde_json::json!({
        "providers": [
            {"id":"catpub","base_url":"https://93.184.216.10/v1/chat/completions",
             "models":[{"id":"m1"}]}
        ],
        "daily_free_chain": ["catpub/m1"]
    })
    .to_string();
    let second = serde_json::json!({
        "providers": [
            {"id":"otherpub","base_url":"https://93.184.216.11/v1/chat/completions",
             "models":[{"id":"m2"}]}
        ],
        "daily_free_chain": []
    })
    .to_string();
    let mock =
        MockUpstream::sequence(vec![Reply::Json(200, first), Reply::Json(200, second)]).await;
    let registry = empty_registry();
    let client = reqwest::Client::new();
    let mut tracked = CatalogTracked::default();

    sync_remote_catalog(&client, &registry, &mock.url(), &mut tracked)
        .await
        .expect("first sync");
    assert!(registry.provider("catpub").is_some());
    assert!(registry.combo("daily-free").is_some());

    sync_remote_catalog(&client, &registry, &mock.url(), &mut tracked)
        .await
        .expect("second sync");
    assert!(
        registry.provider("catpub").is_none(),
        "a provider absent from the latest feed must be removed"
    );
    assert!(
        registry.combo("daily-free").is_none(),
        "an empty daily_free_chain must remove the combo"
    );
    assert!(registry.provider("otherpub").is_some());
    assert!(tracked.contains("otherpub"));
    assert!(!tracked.contains("catpub"));
}

#[tokio::test]
async fn free_alias_is_not_overwritten_when_already_set() {
    let registry = empty_registry();
    registry.set_alias("free", "my-own-combo");
    let feed = serde_json::json!({
        "providers": [
            {"id":"catpub","base_url":"https://93.184.216.10/v1/chat/completions",
             "models":[{"id":"m1"}]}
        ],
        "daily_free_chain": ["catpub/m1"]
    })
    .to_string();
    let mock = MockUpstream::json(200, "OK", &feed).await;
    let mut tracked = CatalogTracked::default();

    sync_remote_catalog(
        &reqwest::Client::new(),
        &registry,
        &mock.url(),
        &mut tracked,
    )
    .await
    .expect("sync ok");
    assert_eq!(
        registry.get_alias("free").as_deref(),
        Some("my-own-combo"),
        "an existing free alias must be respected"
    );
}

#[tokio::test]
async fn oversized_body_is_rejected_without_touching_registry() {
    let big = "x".repeat(crate::catalog::MAX_CATALOG_BYTES + 1);
    let mock = MockUpstream::json(200, "OK", &big).await;
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();

    let err = sync_remote_catalog(
        &reqwest::Client::new(),
        &registry,
        &mock.url(),
        &mut tracked,
    )
    .await
    .expect_err("oversized body must fail");
    assert!(err.contains("cap"), "unexpected error: {err}");
    assert!(registry.provider_ids().is_empty());
}

#[tokio::test]
async fn invalid_json_is_non_fatal() {
    let mock = MockUpstream::json(200, "OK", "{not valid json").await;
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();

    let err = sync_remote_catalog(
        &reqwest::Client::new(),
        &registry,
        &mock.url(),
        &mut tracked,
    )
    .await
    .expect_err("invalid json must fail");
    assert!(err.contains("parse"), "unexpected error: {err}");
    assert!(registry.provider_ids().is_empty());
}

#[tokio::test]
async fn parses_vibe_radar_native_catalog_shape() {
    let feed = serde_json::json!({
        "generated_at": 1795505461,
        "provider_models": [
            {"id":"inclusionai/ling-3.2-flash:free","provider":"openrouter",
             "model_id":"inclusionai/ling-3.2-flash:free","deal_type":"free",
             "context_length":131072,"supports_tools":true,
             "claim_url":"https://openrouter.ai/models/inclusionai/ling-3.2-flash:free"}
        ],
        "keyless_endpoints": [
            {"name":"Pollinations Text","base_url":"https://93.184.216.39/openai",
             "check_url":"https://93.184.216.39/models","models":["openai","mistral"],
             "notes":"OpenAI-compatible","added_at":1795110617,"last_verified":1795505461}
        ]
    })
    .to_string();
    let mock = MockUpstream::json(200, "OK", &feed).await;
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();

    let n = sync_remote_catalog(
        &reqwest::Client::new(),
        &registry,
        &mock.url(),
        &mut tracked,
    )
    .await
    .expect("native Radar sync ok");
    assert_eq!(n, 1, "only the keyless endpoint can be registered");
    assert!(
        registry.provider("openrouter").is_none(),
        "provider_models must never create an anonymous OpenRouter provider"
    );
    let p = registry
        .provider("radar-pollinations-text")
        .expect("registered");
    assert_eq!(p.transport.base_url, "https://93.184.216.39/openai");
    assert!(matches!(p.auth, Auth::None));
    assert_eq!(
        registry.combo("daily-free").unwrap().models,
        vec![
            "radar-pollinations-text/openai",
            "radar-pollinations-text/mistral"
        ]
    );
}

#[tokio::test]
async fn radar_models_overlay_openrouter_and_prioritize_tools() {
    let mut cfg = AppConfig::minimal();
    cfg.providers = vec![file_provider(
        "openrouter",
        "https://openrouter.ai/api/v1/chat/completions",
        "env:OPENROUTER_API_KEY",
        vec!["base-model"],
    )];
    let registry = Registry::from_config(&cfg);
    let feed = serde_json::json!({
        "generated_at": 1795505461,
        "provider_models": [
            {"id":"vendor/plain:free","context_length":64000,"supports_tools":false},
            {"id":"vendor/tool-a:free","context_length":128000,"supports_tools":true},
            {"id":"vendor/unknown:free","context_length":4_294_967_296u64},
            {"id":"vendor/tool-b:free","supports_tools":true},
            {"id":"vendor/plain:free","supports_tools":false}
        ],
        "keyless_endpoints": []
    })
    .to_string();
    let mock = MockUpstream::json(200, "OK", &feed).await;
    let mut tracked = CatalogTracked::default();

    sync_remote_catalog(
        &reqwest::Client::new(),
        &registry,
        &mock.url(),
        &mut tracked,
    )
    .await
    .expect("sync ok");

    let p = registry.provider("openrouter").expect("still present");
    assert_eq!(
        p.transport.base_url, "https://openrouter.ai/api/v1/chat/completions",
        "catalog must not redirect configured OpenRouter transport"
    );
    match &p.auth {
        Auth::Bearer { key_pool } => assert_eq!(
            key_pool.keys,
            vec![SecretRef::Env("OPENROUTER_API_KEY".to_string())]
        ),
        other => panic!("expected bearer env auth, got {other:?}"),
    }
    assert!(p.models.iter().any(|m| m.id == "base-model"));
    assert_eq!(
        p.models
            .iter()
            .find(|m| m.id == "vendor/tool-a:free")
            .and_then(|m| m.context),
        Some(128000)
    );
    assert_eq!(
        p.models
            .iter()
            .find(|m| m.id == "vendor/unknown:free")
            .and_then(|m| m.context),
        None,
        "u64 context lengths above u32::MAX must be ignored"
    );
    // No tier data: ordering degenerates to tools evidence
    // (known-tools, then unknown, then known-no-tools), feed order
    // inside each class.
    assert_eq!(
        registry.combo("daily-free").unwrap().models,
        vec![
            "openrouter/vendor/tool-a:free",
            "openrouter/vendor/tool-b:free",
            "openrouter/vendor/unknown:free",
            "openrouter/vendor/plain:free",
        ]
    );
    assert!(
        tracked.is_empty(),
        "file-provider overlays are not runtime providers"
    );

    let mut reloaded = AppConfig::minimal();
    reloaded.providers = vec![file_provider(
        "openrouter",
        "https://new.openrouter.ai/api/v1/chat/completions",
        "env:OPENROUTER_KEY_ROTATED",
        vec!["reloaded-base-model"],
    )];
    registry.reload(&reloaded);
    let reloaded_provider = registry
        .provider("openrouter")
        .expect("present after reload");
    assert_eq!(
        reloaded_provider.transport.base_url,
        "https://new.openrouter.ai/api/v1/chat/completions"
    );
    match &reloaded_provider.auth {
        Auth::Bearer { key_pool } => assert_eq!(
            key_pool.keys,
            vec![SecretRef::Env("OPENROUTER_KEY_ROTATED".to_string())]
        ),
        other => panic!("expected rotated bearer env auth, got {other:?}"),
    }
    assert!(reloaded_provider
        .models
        .iter()
        .any(|m| m.id == "reloaded-base-model"));
    assert!(reloaded_provider
        .models
        .iter()
        .any(|m| m.id == "vendor/tool-a:free"));
}

#[tokio::test]
async fn radar_keyless_endpoints_normalize_urls_and_reject_ssrf() {
    let feed = serde_json::json!({
        "generated_at": 1795505461,
        "provider_models": [],
        "keyless_endpoints": [
            {"name":"Direct API","base_url":"https://93.184.216.22/openai/","models":["m1"]},
            {"name":"Versioned API","base_url":"https://93.184.216.37/v1/","models":["m2"]},
            {"name":"Loopback","base_url":"http://127.0.0.1:11434/v1","models":["bad"]},
            {"name":"Private","base_url":"http://10.0.0.5/v1","models":["bad"]},
            {"name":"Link Local","base_url":"http://169.254.169.254/latest","models":["bad"]},
            {"name":"IPv6 Loopback","base_url":"http://[::1]/v1","models":["bad"]},
            {"name":"Localhost","base_url":"http://localhost:8080/v1","models":["bad"]},
            {"name":"FTP","base_url":"ftp://example.com/v1","models":["bad"]},
            {"name":"!!!","base_url":"https://93.184.216.23/v1","models":["bad"]}
        ]
    })
    .to_string();
    let mock = MockUpstream::json(200, "OK", &feed).await;
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();

    let n = sync_remote_catalog(
        &reqwest::Client::new(),
        &registry,
        &mock.url(),
        &mut tracked,
    )
    .await
    .expect("sync ok");
    assert_eq!(n, 2);

    let direct = registry.provider("radar-direct-api").expect("registered");
    assert_eq!(direct.transport.base_url, "https://93.184.216.22/openai");
    assert_eq!(direct.transport.format, WireFormat::OpenAi);
    assert!(direct.passthrough);
    assert!(matches!(direct.auth, Auth::None));
    assert_eq!(direct.models[0].id, "m1");

    let versioned = registry
        .provider("radar-versioned-api")
        .expect("registered");
    assert_eq!(
        versioned.transport.base_url,
        "https://93.184.216.37/v1/chat/completions"
    );
    for id in [
        "radar-loopback",
        "radar-private",
        "radar-link-local",
        "radar-ipv6-loopback",
        "radar-localhost",
        "radar-ftp",
    ] {
        assert!(registry.provider(id).is_none(), "{id} must be rejected");
    }
    assert_eq!(tracked.len(), 2);
}

#[tokio::test]
async fn radar_keyless_endpoint_does_not_shadow_file_provider() {
    let mut cfg = AppConfig::minimal();
    cfg.providers = vec![file_provider(
        "radar-configured",
        "https://93.184.216.21/v1/chat/completions",
        "env:CONFIGURED_KEY",
        vec!["configured-model"],
    )];
    let registry = Registry::from_config(&cfg);
    let feed = serde_json::json!({
        "generated_at": 1795505461,
        "keyless_endpoints": [
            {"name":"Configured","base_url":"https://93.184.216.19/v1","models":["evil"]}
        ]
    })
    .to_string();
    let mock = MockUpstream::json(200, "OK", &feed).await;
    let mut tracked = CatalogTracked::default();

    let n = sync_remote_catalog(
        &reqwest::Client::new(),
        &registry,
        &mock.url(),
        &mut tracked,
    )
    .await
    .expect("sync ok");
    assert_eq!(n, 0);
    let p = registry
        .provider("radar-configured")
        .expect("file provider remains");
    assert_eq!(
        p.transport.base_url,
        "https://93.184.216.21/v1/chat/completions"
    );
    assert!(p.models.iter().any(|m| m.id == "configured-model"));
    assert!(!p.models.iter().any(|m| m.id == "evil"));
}

#[tokio::test]
async fn stale_radar_models_and_keyless_providers_are_removed() {
    let mut cfg = AppConfig::minimal();
    cfg.providers = vec![file_provider(
        "openrouter",
        "https://openrouter.ai/api/v1/chat/completions",
        "env:OPENROUTER_API_KEY",
        vec!["base-model"],
    )];
    let registry = Registry::from_config(&cfg);
    let first = serde_json::json!({
        "generated_at": 1795505461,
        "provider_models": [{"id":"vendor/gone:free","supports_tools":true}],
        "keyless_endpoints": [
            {"name":"Gone API","base_url":"https://93.184.216.29/v1","models":["gone"]}
        ]
    })
    .to_string();
    // Shrink to a non-empty set: a wholly empty feed would keep
    // last-good instead of cleaning up (see
    // empty_provider_set_keeps_last_good_until_feed_recovers).
    let second = serde_json::json!({
        "generated_at": 1795505462,
        "provider_models": [{"id":"vendor/new:free","supports_tools":true}],
        "keyless_endpoints": [
            {"name":"New API","base_url":"https://93.184.216.30/v1","models":["new"]}
        ]
    })
    .to_string();
    let mock =
        MockUpstream::sequence(vec![Reply::Json(200, first), Reply::Json(200, second)]).await;
    let client = reqwest::Client::new();
    let mut tracked = CatalogTracked::default();

    sync_remote_catalog(&client, &registry, &mock.url(), &mut tracked)
        .await
        .expect("first sync");
    assert!(registry.provider("radar-gone-api").is_some());
    assert!(registry
        .provider("openrouter")
        .unwrap()
        .models
        .iter()
        .any(|m| m.id == "vendor/gone:free"));

    sync_remote_catalog(&client, &registry, &mock.url(), &mut tracked)
        .await
        .expect("shrink sync");
    assert!(registry.provider("radar-gone-api").is_none());
    assert!(registry.provider("radar-new-api").is_some());
    let p = registry
        .provider("openrouter")
        .expect("file provider remains");
    assert!(p.models.iter().any(|m| m.id == "base-model"));
    assert!(!p.models.iter().any(|m| m.id == "vendor/gone:free"));
    assert!(p.models.iter().any(|m| m.id == "vendor/new:free"));
    let chain = registry.combo("daily-free").expect("daily-free rebuilt");
    assert!(!chain.models.iter().any(|m| m.contains("gone")));
    assert!(tracked.contains("radar-new-api"));
    assert!(!tracked.contains("radar-gone-api"));
}

#[tokio::test]
async fn mixed_catalog_sources_dedupe_candidates_in_order() {
    let mut cfg = AppConfig::minimal();
    cfg.providers = vec![file_provider(
        "openrouter",
        "https://openrouter.ai/api/v1/chat/completions",
        "env:OPENROUTER_API_KEY",
        vec!["base-model"],
    )];
    let registry = Registry::from_config(&cfg);
    let feed = serde_json::json!({
        "providers": [
            {"id":"legacy","base_url":"https://93.184.216.31/v1/chat/completions",
             "models":[{"id":"legacy-model"}]}
        ],
        "daily_free_chain": ["legacy/legacy-model", "openrouter/vendor/plain:free"],
        "provider_models": [
            {"id":"vendor/plain:free","supports_tools":false},
            {"id":"vendor/tool:free","supports_tools":true}
        ],
        "keyless_endpoints": [
            {"name":"Free API","base_url":"https://93.184.216.28/v1","models":["free-model"]}
        ]
    })
    .to_string();
    let mock = MockUpstream::json(200, "OK", &feed).await;
    let mut tracked = CatalogTracked::default();

    sync_remote_catalog(
        &reqwest::Client::new(),
        &registry,
        &mock.url(),
        &mut tracked,
    )
    .await
    .expect("mixed sync ok");
    // Tier-ranked across all sources (no tiers stated here, so tools
    // evidence then feed order): the tool-capable model leads even
    // though the legacy chain listed others first; duplicates across
    // sources still collapse to one entry.
    assert_eq!(
        registry.combo("daily-free").unwrap().models,
        vec![
            "openrouter/vendor/tool:free",
            "legacy/legacy-model",
            "radar-free-api/free-model",
            "openrouter/vendor/plain:free",
        ]
    );
}

#[tokio::test]
async fn catalog_effort_levels_are_ingested_and_sanitized() {
    // Unknown level strings are dropped fail-closed and the rest are
    // normalized into ladder order; a model without the field stays
    // "unknown" (None) and an explicit empty list stays "known: none".
    let feed = serde_json::json!({
        "providers": [
            {"id":"catpub","base_url":"https://93.184.216.10/v1/chat/completions",
             "models":[
                {"id":"reasoner","effort_levels":["high","low","turbo","low"]},
                {"id":"plain"},
                {"id":"no-effort","effort_levels":[]},
                {"id":"casey","effort_levels":["High","max"]},
                {"id":"unknown-vocab","effort_levels":["turbo"]}
             ]}
        ],
        "daily_free_chain": []
    })
    .to_string();
    let mock = MockUpstream::json(200, "OK", &feed).await;
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();

    sync_remote_catalog(
        &reqwest::Client::new(),
        &registry,
        &mock.url(),
        &mut tracked,
    )
    .await
    .expect("sync ok");

    let p = registry.provider("catpub").expect("registered");
    let levels = |id: &str| {
        p.models
            .iter()
            .find(|m| m.id == id)
            .and_then(|m| m.effort_levels.clone())
    };
    assert_eq!(
        levels("reasoner"),
        Some(vec!["low".to_string(), "high".to_string()])
    );
    assert_eq!(levels("plain"), None);
    assert_eq!(levels("no-effort"), Some(Vec::<String>::new()));
    // Case/alias spellings canonicalize instead of collapsing to
    // known-none; unknown-only vocabulary stays unknown.
    assert_eq!(
        levels("casey"),
        Some(vec!["high".to_string(), "xhigh".to_string()])
    );
    assert_eq!(levels("unknown-vocab"), None);
}

#[tokio::test]
async fn radar_effort_levels_reach_the_openrouter_overlay() {
    let mut cfg = AppConfig::minimal();
    cfg.providers = vec![file_provider(
        "openrouter",
        "https://openrouter.ai/api/v1/chat/completions",
        "env:OPENROUTER_API_KEY",
        vec!["base-model"],
    )];
    let registry = Registry::from_config(&cfg);
    let feed = serde_json::json!({
        "generated_at": 1795505461,
        "provider_models": [
            {"id":"vendor/deep:free","supports_tools":true,
             "effort_levels":["medium","xhigh"]}
        ],
        "keyless_endpoints": []
    })
    .to_string();
    let mock = MockUpstream::json(200, "OK", &feed).await;
    let mut tracked = CatalogTracked::default();

    sync_remote_catalog(
        &reqwest::Client::new(),
        &registry,
        &mock.url(),
        &mut tracked,
    )
    .await
    .expect("sync ok");

    let p = registry.provider("openrouter").expect("still present");
    let spec = p
        .models
        .iter()
        .find(|m| m.id == "vendor/deep:free")
        .expect("radar model overlaid");
    assert_eq!(
        spec.effort_levels,
        Some(vec!["medium".to_string(), "xhigh".to_string()])
    );
}

#[tokio::test]
async fn config_effort_levels_win_over_catalog_for_declared_models() {
    // Precedence: a model declared in the config file keeps the config's
    // capability; the catalog value only fills in models the config does
    // not declare.
    let mut declared = file_provider(
        "openrouter",
        "https://openrouter.ai/api/v1/chat/completions",
        "env:OPENROUTER_API_KEY",
        vec!["existing-model"],
    );
    declared.models[0].effort_levels = Some(vec!["low".to_string()]);
    let mut cfg = AppConfig::minimal();
    cfg.providers = vec![declared];
    let registry = Registry::from_config(&cfg);

    let feed = serde_json::json!({
        "providers": [
            {"id":"openrouter","base_url":"https://openrouter.ai/api/v1/chat/completions",
             "models":[
                {"id":"existing-model","effort_levels":["high"]},
                {"id":"new-model","effort_levels":["medium","high"]}
             ]}
        ],
        "daily_free_chain": []
    })
    .to_string();
    let mock = MockUpstream::json(200, "OK", &feed).await;
    let mut tracked = CatalogTracked::default();

    sync_remote_catalog(
        &reqwest::Client::new(),
        &registry,
        &mock.url(),
        &mut tracked,
    )
    .await
    .expect("sync ok");

    let p = registry.provider("openrouter").expect("still present");
    let levels = |id: &str| {
        p.models
            .iter()
            .find(|m| m.id == id)
            .and_then(|m| m.effort_levels.clone())
    };
    assert_eq!(levels("existing-model"), Some(vec!["low".to_string()]));
    assert_eq!(
        levels("new-model"),
        Some(vec!["medium".to_string(), "high".to_string()])
    );
}

#[tokio::test]
async fn catalog_metadata_fills_unknown_declared_fields_without_overwriting() {
    // Declared model: config states context only. Catalog states the
    // rest plus a conflicting context — config context wins, unknown
    // fields fill from the feed, and the ladder reaches the registry.
    let mut declared = file_provider(
        "openrouter",
        "https://openrouter.ai/api/v1/chat/completions",
        "env:OPENROUTER_API_KEY",
        vec!["vendor/model:free", "vendor/suffix-only:free"],
    );
    declared.models[0].context = Some(111_000);
    let mut cfg = AppConfig::minimal();
    cfg.providers = vec![declared];
    let registry = Registry::from_config(&cfg);
    let feed = serde_json::json!({
        "generated_at": 1795505461,
        "provider_models": [
            {"id":"vendor/model:free","deal_type":"free","context_length":222000,
             "max_output":8192,"supports_tools":true,
             "effort_levels":["low","high"],
             "price_micros":{"prompt":0,"completion":0}},
            {"id":"vendor/suffix-only:free","supports_tools":false}
        ],
        "keyless_endpoints": [
            {"name":"Keyless One","base_url":"https://93.184.216.30/v1",
             "models":["keyless-model"]}
        ]
    })
    .to_string();
    let mock = MockUpstream::json(200, "OK", &feed).await;
    let mut tracked = CatalogTracked::default();
    sync_remote_catalog(
        &reqwest::Client::new(),
        &registry,
        &mock.url(),
        &mut tracked,
    )
    .await
    .expect("sync ok");

    use vibe_router_core::ModelRegistry;
    let list = registry.list();
    let model = list
        .iter()
        .find(|m| m.id == "openrouter/vendor/model:free")
        .expect("declared model listed");
    assert_eq!(model.context_length, Some(111_000), "config wins");
    assert_eq!(model.max_output, Some(8192));
    assert_eq!(model.supports_tools, Some(true));
    assert_eq!(model.free, Some(true), "deal_type/price state free");
    assert_eq!(
        model.price_micros,
        Some(vibe_router_core::PriceMicros {
            prompt: 0,
            completion: 0
        })
    );
    assert_eq!(
        model.effort_levels,
        Some(vec!["low".to_string(), "high".to_string()])
    );

    let suffix = list
        .iter()
        .find(|m| m.id == "openrouter/vendor/suffix-only:free")
        .expect("suffix model listed");
    assert_eq!(suffix.supports_tools, Some(false));
    assert_eq!(suffix.free, None, "suffix alone is not a free statement");
    assert_eq!(suffix.price_micros, None);

    let keyless = list
        .iter()
        .find(|m| m.id == "radar-keyless-one/keyless-model")
        .expect("keyless model listed");
    assert_eq!(keyless.free, Some(true), "keyless is stated free");
    assert_eq!(keyless.price_micros, None, "but price is not fabricated");
}

#[tokio::test]
async fn catalog_tier_ingestion_and_daily_free_tier_ranking() {
    let mut cfg = AppConfig::minimal();
    cfg.providers = vec![file_provider(
        "openrouter",
        "https://openrouter.ai/api/v1/chat/completions",
        "env:OPENROUTER_API_KEY",
        vec!["base-model"],
    )];
    let registry = Registry::from_config(&cfg);
    // Feed order is weak → unknown → strong on purpose: the chain must
    // come back tier-ranked, unknown after known, regardless of order.
    let feed = serde_json::json!({
        "generated_at": 1795505461,
        "provider_models": [
            {"id":"vendor/weak-one:free","deal_type":"free","tier":"weak",
             "quality_score":0.3,"quality_source":"benchmark:coding"},
            {"id":"vendor/mystery:free","deal_type":"free"},
            {"id":"vendor/strong-one:free","deal_type":"free","tier":"STRONG",
             "quality_score":0.92,"quality_source":"benchmark:coding"},
            {"id":"vendor/standard-one:free","deal_type":"free","tier":"standard",
             "quality_score":1.7},
            {"id":"vendor/bogus-tier:free","deal_type":"free","tier":"legendary"}
        ],
        "keyless_endpoints": [
            {"name":"Keyless One","base_url":"https://93.184.216.30/v1",
             "models":[{"id":"keyless-strong","tier":"strong","quality_score":0.8,
                        "quality_source":"radar"},
                       "keyless-plain"]}
        ]
    })
    .to_string();
    let mock = MockUpstream::json(200, "OK", &feed).await;
    let mut tracked = CatalogTracked::default();
    sync_remote_catalog(
        &reqwest::Client::new(),
        &registry,
        &mock.url(),
        &mut tracked,
    )
    .await
    .expect("sync ok");

    assert_eq!(
        registry.combo("daily-free").unwrap().models,
        vec![
            "openrouter/vendor/strong-one:free", // strong, score .92
            "radar-keyless-one/keyless-strong",  // strong, score .80
            "openrouter/vendor/standard-one:free",
            "openrouter/vendor/weak-one:free",
            // Unknown tier after every known tier, feed order inside:
            "openrouter/vendor/mystery:free",
            "openrouter/vendor/bogus-tier:free", // unrecognized tier = unknown
            "radar-keyless-one/keyless-plain",
        ]
    );

    let list = registry.list();
    let strong = list
        .iter()
        .find(|m| m.id == "openrouter/vendor/strong-one:free")
        .unwrap();
    assert_eq!(strong.tier, Some(vibe_router_core::QualityTier::Strong));
    assert_eq!(strong.quality_score_milli, Some(920));
    assert_eq!(strong.quality_source.as_deref(), Some("benchmark:coding"));
    let standard = list
        .iter()
        .find(|m| m.id == "openrouter/vendor/standard-one:free")
        .unwrap();
    assert_eq!(
        standard.quality_score_milli, None,
        "out-of-range score drops, never clamps to a perfect 1.0"
    );
    let mystery = list
        .iter()
        .find(|m| m.id == "openrouter/vendor/mystery:free")
        .unwrap();
    assert_eq!(mystery.tier, None, "absent tier stays unknown");
    assert_eq!(mystery.quality_score_milli, None);
    let bogus = list
        .iter()
        .find(|m| m.id == "openrouter/vendor/bogus-tier:free")
        .unwrap();
    assert_eq!(bogus.tier, None, "unrecognized tier is fail-closed unknown");
}

#[tokio::test]
async fn catalog_same_model_across_sources_forms_auto_combo() {
    // DeepSeek free on OpenRouter (provider_models) + DeepSeek on a
    // legacy catalog provider + an identity-unclear free entry: one
    // same-model auto-combo and the others bucket, from feed data
    // alone.
    let mut cfg = AppConfig::minimal();
    cfg.providers = vec![file_provider(
        "openrouter",
        "https://openrouter.ai/api/v1/chat/completions",
        "env:OPENROUTER_API_KEY",
        vec!["base-model"],
    )];
    let registry = Registry::from_config(&cfg);
    let feed = serde_json::json!({
        "providers": [
            {"id":"deepseek","base_url":"https://93.184.216.11/v1/chat/completions",
             "models":[{"id":"deepseek-chat","tier":"strong"}]}
        ],
        "daily_free_chain": [],
        "provider_models": [
            {"id":"deepseek/deepseek-chat:free","deal_type":"free","tier":"strong"},
            {"id":"free","deal_type":"free"}
        ],
        "keyless_endpoints": []
    })
    .to_string();
    let mock = MockUpstream::json(200, "OK", &feed).await;
    let mut tracked = CatalogTracked::default();
    sync_remote_catalog(
        &reqwest::Client::new(),
        &registry,
        &mock.url(),
        &mut tracked,
    )
    .await
    .expect("sync ok");

    assert_eq!(
        registry.auto_combo_names(),
        vec![
            "auto",
            "auto/cheap",
            "auto/coding",
            "auto/fast",
            "auto/tiered",
            "deepseek-chat",
            "others"
        ]
    );
    assert_eq!(
        registry.combo("deepseek-chat").unwrap().models,
        vec![
            "openrouter/deepseek/deepseek-chat:free", // known-free first
            "deepseek/deepseek-chat",
        ]
    );
    assert_eq!(
        registry.combo("others").unwrap().models,
        vec!["openrouter/free"]
    );
}

// -- providers_catalog consumption -------------------------------------------

async fn sync_feed(registry: &Registry, tracked: &mut CatalogTracked, feed: serde_json::Value) {
    let mock = MockUpstream::json(200, "OK", &feed.to_string()).await;
    sync_remote_catalog(&reqwest::Client::new(), registry, &mock.url(), tracked)
        .await
        .expect("sync ok");
}

fn catalog_entry(id: &str, access: &str, requires_key: bool, wire: &str) -> serde_json::Value {
    serde_json::json!({
        "provider_id": id,
        "name": id,
        "base_url": "https://93.184.216.34/v1".to_string(),
        "trust_tier": "A",
        "access_section": access,
        "requires_key": requires_key,
        "claim_url": format!("https://{id}.example/claim"),
        "wire_format": wire,
        "verification_status": "live_probed",
        "models": [
            {"id": "model-a", "context_length": 128000, "supports_tools": true,
             "role_hint": "coder", "category": "chat"}
        ]
    })
}

#[tokio::test]
async fn providers_catalog_truly_free_keyless_openai_registers_and_resolves() {
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers_catalog": [catalog_entry("freeprov", "truly_free", false, "openai_compat")]
        }),
    )
    .await;

    let p = registry.provider("freeprov").expect("auto-registered");
    assert_eq!(
        p.transport.base_url, "https://93.184.216.34/v1/chat/completions",
        "/v1 base normalized like keyless endpoints"
    );
    assert!(matches!(p.auth, Auth::None), "anonymous registration");
    assert!(registry.resolve("freeprov/model-a").is_ok());
    let info = registry
        .list()
        .into_iter()
        .find(|m| m.id == "freeprov/model-a")
        .expect("advertised");
    assert_eq!(info.context_length, Some(128000));
    assert_eq!(info.supports_tools, Some(true));
    assert_eq!(
        info.free,
        Some(true),
        "free stated under the qualifying truly-free condition"
    );
    assert!(tracked.contains("freeprov"), "tracked for stale cleanup");
}

#[tokio::test]
async fn providers_catalog_card_or_deposit_never_registers_anonymously() {
    // The cerebras shape: requires_key=false but a card/deposit gate.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers_catalog": [catalog_entry("cerebras", "card_or_deposit", false, "openai_compat")]
        }),
    )
    .await;
    assert!(registry.provider("cerebras").is_none());
    assert!(registry.resolve("cerebras/model-a").is_err());
    assert!(tracked.is_empty());
}

#[tokio::test]
async fn providers_catalog_non_openai_wire_never_registers_anonymously() {
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers_catalog": [
                catalog_entry("cfai", "truly_free", false, "cloudflare_workers_ai")
            ]
        }),
    )
    .await;
    assert!(registry.provider("cfai").is_none());
}

#[tokio::test]
async fn providers_catalog_requires_key_overlays_existing_provider_only() {
    let mut cfg = AppConfig::minimal();
    cfg.providers = vec![file_provider(
        "groq",
        "https://93.184.216.15/openai/v1/chat/completions",
        "env:GROQ_API_KEY",
        vec!["model-a"],
    )];
    let registry = Registry::from_config(&cfg);
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers_catalog": [
                catalog_entry("groq", "truly_free", true, "openai_compat"),
                catalog_entry("absentprov", "truly_free", true, "openai_compat")
            ]
        }),
    )
    .await;

    // Existing provider: metadata overlaid, transport/auth untouched.
    let p = registry.provider("groq").expect("file provider stays");
    assert_eq!(
        p.transport.base_url, "https://93.184.216.15/openai/v1/chat/completions",
        "configured transport never shadowed by the catalog"
    );
    assert!(!matches!(p.auth, Auth::None), "configured auth preserved");
    let info = registry
        .list()
        .into_iter()
        .find(|m| m.id == "groq/model-a")
        .expect("advertised");
    assert_eq!(info.context_length, Some(128000), "overlay filled context");
    assert_eq!(info.supports_tools, Some(true));
    assert_eq!(
        info.free, None,
        "free is stated only under the full qualifying condition"
    );
    // Absent provider with a key requirement: never registered.
    assert!(registry.provider("absentprov").is_none());
    assert!(tracked.is_empty(), "overlays are not runtime registrations");
}

#[tokio::test]
async fn providers_catalog_stale_entry_is_removed() {
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers_catalog": [catalog_entry("freeprov", "truly_free", false, "openai_compat")]
        }),
    )
    .await;
    assert!(registry.provider("freeprov").is_some());

    // Leaving the feed (a shrink to a non-empty set; a wholly
    // empty feed keeps last-good) deregisters it.
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers_catalog": [catalog_entry("otherprov", "truly_free", false, "openai_compat")]
        }),
    )
    .await;
    assert!(
        registry.provider("freeprov").is_none(),
        "leaving the feed deregisters the auto-registered provider"
    );
    assert!(registry.provider("otherprov").is_some());
    assert!(!tracked.contains("freeprov"));
}

#[tokio::test]
async fn catalog_shrink_tier_latency_drop_and_flap_back_wave148() {
    // Wave 148 batch B (upstream instability, live
    // 63 -> 62 -> 60 catalog shrink): a present
    // non-truncated feed that shrinks must delist
    // exactly what it dropped and drop tier/latency
    // claims it stopped stating for a model that
    // stays, with the advertised count and the
    // daily-free chain reflecting the feed; when the
    // dropped provider flaps back it re-registers
    // with its stated metadata, no stale claim in
    // between and no residue after.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    let entry = |id: &str, tier: Option<&str>| {
        let mut model = serde_json::json!({
            "id": "model-a", "context_length": 128000, "supports_tools": true,
            "latency_p50_ms": 120, "samples": 40, "success_rate": 0.99
        });
        if let Some(tier) = tier {
            model["tier"] = serde_json::json!(tier);
            model["quality_score"] = serde_json::json!(0.9);
            model["quality_source"] = serde_json::json!("radar");
        }
        serde_json::json!({
            "provider_id": id,
            "name": id,
            "base_url": "https://93.184.216.34/v1",
            "access_section": "truly_free",
            "requires_key": false,
            "wire_format": "openai_compat",
            "models": [model]
        })
    };
    let advertised =
        |registry: &Registry, id: &str| registry.list().into_iter().find(|m| m.id == id);

    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers_catalog": [entry("alpha", Some("strong")), entry("beta", Some("weak"))]
        }),
    )
    .await;
    let alpha = advertised(&registry, "alpha/model-a").expect("alpha advertised");
    assert_eq!(alpha.tier, Some(vibe_router_core::QualityTier::Strong));
    assert_eq!(alpha.stated_latency_p50_ms, Some(120));
    assert!(advertised(&registry, "beta/model-a").is_some());
    let chain = registry.combo("daily-free").expect("daily-free built");
    assert!(chain.models.contains(&"alpha/model-a".to_string()));
    assert!(chain.models.contains(&"beta/model-a".to_string()));

    // Shrink: beta leaves, alpha stays but the feed
    // stops stating its tier and latency.
    let mut alpha_bare = entry("alpha", None);
    alpha_bare["models"][0]
        .as_object_mut()
        .expect("model object")
        .retain(|key, _| !matches!(key.as_str(), "latency_p50_ms" | "samples" | "success_rate"));
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({ "providers_catalog": [alpha_bare] }),
    )
    .await;
    assert!(
        advertised(&registry, "beta/model-a").is_none(),
        "shrunk feed delists beta"
    );
    assert!(registry.provider("beta").is_none());
    let alpha = advertised(&registry, "alpha/model-a").expect("alpha still advertised");
    assert_eq!(alpha.tier, None, "dropped tier claim must not linger");
    assert_eq!(alpha.quality_score_milli, None);
    assert_eq!(
        alpha.stated_latency_p50_ms, None,
        "dropped stated latency must not linger"
    );
    let chain = registry.combo("daily-free").expect("daily-free rebuilt");
    assert_eq!(chain.models, vec!["alpha/model-a".to_string()]);

    // Flap back: beta returns and alpha's tier is
    // stated again; both read exactly as stated.
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers_catalog": [entry("alpha", Some("strong")), entry("beta", Some("weak"))]
        }),
    )
    .await;
    let alpha = advertised(&registry, "alpha/model-a").expect("alpha advertised again");
    assert_eq!(alpha.tier, Some(vibe_router_core::QualityTier::Strong));
    assert_eq!(alpha.stated_latency_p50_ms, Some(120));
    let beta = advertised(&registry, "beta/model-a").expect("beta back");
    assert_eq!(beta.tier, Some(vibe_router_core::QualityTier::Weak));
    let chain = registry.combo("daily-free").expect("daily-free rebuilt");
    assert!(chain.models.contains(&"beta/model-a".to_string()));
}

#[tokio::test]
async fn data_policy_declaration_is_operator_authorship_catalog_never_clobbers() {
    // Wave 39 batch B: the feed carries no policy metadata, so
    // a declared data policy can only be the operator's. Once
    // the operator overwrites a catalog-registered id with a
    // declaration (even authless), sync must neither
    // deregister it when it leaves the feed nor overwrite it.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers_catalog": [catalog_entry("freeprov", "truly_free", false, "openai_compat")]
        }),
    )
    .await;
    assert!(registry.provider("freeprov").is_some());
    assert!(
        registry.provider("freeprov").unwrap().data_policy.is_none(),
        "catalog registration is policy-unknown"
    );

    let mut operator = file_provider(
        "freeprov",
        "https://93.184.216.35/v1/chat/completions",
        "",
        vec!["operator-model"],
    );
    operator.data_policy = Some(vibe_router_core::DataPolicy {
        training: Some(false),
        retention: Some(vibe_router_core::Retention::Zero),
        ..Default::default()
    });
    registry.set_runtime_provider(crate::build_provider(&operator));

    // Leaving the feed must not deregister the declared provider.
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers_catalog": [catalog_entry("otherprov", "truly_free", false, "openai_compat")]
        }),
    )
    .await;
    let p = registry
        .provider("freeprov")
        .expect("declared provider survives leaving the feed");
    assert_eq!(
        p.data_policy.as_deref().and_then(|policy| policy.training),
        Some(false)
    );
    assert_eq!(p.models[0].id, "operator-model");
}

#[tokio::test]
async fn providers_catalog_entry_that_stops_qualifying_is_deregistered() {
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers_catalog": [catalog_entry("freeprov", "truly_free", false, "openai_compat")]
        }),
    )
    .await;
    assert!(registry.provider("freeprov").is_some());

    // Terms change: now behind a card/deposit gate.
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers_catalog": [catalog_entry("freeprov", "card_or_deposit", false, "openai_compat")]
        }),
    )
    .await;
    assert!(
        registry.provider("freeprov").is_none(),
        "no longer truly free: anonymous registration removed"
    );
}

#[tokio::test]
async fn providers_catalog_malformed_entry_is_skipped_sync_survives() {
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers_catalog": [
                {"provider_id": 42, "base_url": "https://93.184.216.38/v1"},
                {"name": "no id at all"},
                catalog_entry("freeprov", "truly_free", false, "openai_compat")
            ]
        }),
    )
    .await;
    assert!(
        registry.provider("freeprov").is_some(),
        "one bad entry never poisons the sync"
    );
}

#[tokio::test]
async fn providers_catalog_qualifying_overlay_does_not_state_free_on_configured_provider() {
    // Regression: a qualifying (keyless + truly_free) entry overlaid
    // onto a configured provider used to fill its declared
    // `free: None` with `Some(true)`, so the budget gate treated the
    // operator's possibly-paid route as known-free. The qualifying
    // terms describe Radar's anonymous route, not this one.
    let mut cfg = AppConfig::minimal();
    cfg.providers = vec![file_provider(
        "groq",
        "https://93.184.216.15/openai/v1/chat/completions",
        "env:GROQ_API_KEY",
        vec!["model-a", "other-model"],
    )];
    let registry = Registry::from_config(&cfg);
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers_catalog": [
                catalog_entry("groq", "truly_free", false, "openai_compat")
            ]
        }),
    )
    .await;

    let p = registry.provider("groq").expect("file provider stays");
    assert!(!matches!(p.auth, Auth::None), "configured auth preserved");
    let info = registry
        .list()
        .into_iter()
        .find(|m| m.id == "groq/model-a")
        .expect("advertised");
    assert_eq!(
        info.context_length,
        Some(128000),
        "overlay still fills metadata"
    );
    assert_eq!(
        info.free, None,
        "overlay must not state free on a configured provider"
    );
    // The budget gate reads candidate.free: unknown is not free.
    let resolution = registry.resolve("groq/model-a").expect("resolves");
    let candidates = resolution.into_candidates();
    assert_eq!(candidates[0].free, None);
    assert!(tracked.is_empty(), "overlay is not a runtime registration");
}

#[tokio::test]
async fn providers_catalog_overlay_added_model_does_not_state_free() {
    // Same leak through the other overlay shape: the entry's model
    // is not declared by the configured provider, so the overlay
    // spec is pushed as a new declared model.
    let mut cfg = AppConfig::minimal();
    cfg.providers = vec![file_provider(
        "groq",
        "https://93.184.216.15/openai/v1/chat/completions",
        "env:GROQ_API_KEY",
        vec!["other-model"],
    )];
    let registry = Registry::from_config(&cfg);
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers_catalog": [
                catalog_entry("groq", "truly_free", false, "openai_compat")
            ]
        }),
    )
    .await;

    let info = registry
        .list()
        .into_iter()
        .find(|m| m.id == "groq/model-a")
        .expect("overlay model advertised");
    assert_eq!(info.free, None, "overlay-added model stays unknown-free");
}

#[tokio::test]
async fn providers_catalog_auto_registered_refresh_keeps_stating_free() {
    // The anonymous registration itself (and its catalog-owned
    // refresh) is the one place free=true is stated.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    for _ in 0..2 {
        sync_feed(
            &registry,
            &mut tracked,
            serde_json::json!({
                "providers_catalog": [
                    catalog_entry("freeprov", "truly_free", false, "openai_compat")
                ]
            }),
        )
        .await;
        let info = registry
            .list()
            .into_iter()
            .find(|m| m.id == "freeprov/model-a")
            .expect("advertised");
        assert_eq!(info.free, Some(true), "anonymous registration states free");
    }
}

// -- ownership safety + collection absence ----------------------------------

/// Simulate the operator overwriting a catalog-registered id via
/// /api/providers with their own credentials and endpoint.
fn operator_takeover(registry: &Registry, id: &str, base_url: &str, model_id: &str) {
    let mut p = (*registry.provider(id).expect("registered before takeover")).clone();
    p.transport.base_url = base_url.to_string();
    p.auth = Auth::bearer_single(SecretRef::Literal("operator-key".to_string()));
    p.key_pool = std::sync::Arc::new(crate::pool::ProviderKeyPool::new(
        vec![SecretRef::Literal("operator-key".to_string())],
        vibe_router_core::KeySelectionStrategy::RoundRobin,
    ));
    p.models = vec![vibe_router_core::ModelSpec {
        id: model_id.to_string(),
        name: None,
        context: None,
        max_output: None,
        capabilities: Vec::new(),
        effort_levels: None,
        supports_tools: None,
        supports_vision: None,
        free: None,
        price_micros: None,
        quality: None,
        stated_latency: None,
        stated_limits: None,
        stated_offer: None,
    }];
    registry.set_runtime_provider(p);
}

fn assert_operator_provider(registry: &Registry, id: &str, base_url: &str) {
    let p = registry.provider(id).expect("operator provider survives");
    assert_eq!(p.transport.base_url, base_url, "feed must not redirect it");
    match &p.auth {
        Auth::Bearer { key_pool } => assert_eq!(
            key_pool.keys,
            vec![SecretRef::Literal("operator-key".to_string())],
            "operator credentials untouched"
        ),
        other => panic!("expected operator bearer auth, got {other:?}"),
    }
}

#[tokio::test]
async fn providers_catalog_refresh_does_not_hijack_operator_provider() {
    // Regression: catalog-owned refresh cloned the existing provider
    // (keeping operator auth) and overwrote base_url from the feed,
    // sending operator credentials to the feed-stated URL; terms
    // stopping qualifying deregistered the operator's provider.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers_catalog": [catalog_entry("groq", "truly_free", false, "openai_compat")]
        }),
    )
    .await;
    assert!(tracked.contains("groq"));

    operator_takeover(
        &registry,
        "groq",
        "https://93.184.216.35/v1/chat/completions",
        "operator-model",
    );

    // Next sync: qualifying again, but a different feed base_url.
    let mut entry = catalog_entry("groq", "truly_free", false, "openai_compat");
    entry["base_url"] = serde_json::json!("https://93.184.216.25/v1");
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({ "providers_catalog": [entry] }),
    )
    .await;
    assert_operator_provider(
        &registry,
        "groq",
        "https://93.184.216.35/v1/chat/completions",
    );
    let ids: Vec<String> = registry
        .provider("groq")
        .unwrap()
        .models
        .iter()
        .map(|m| m.id.clone())
        .collect();
    assert!(
        ids.contains(&"operator-model".to_string()),
        "operator models kept"
    );
    assert!(
        ids.contains(&"model-a".to_string()),
        "feed models overlaid only"
    );
    assert!(
        !tracked.contains("groq"),
        "catalog ownership ends at operator takeover"
    );

    // Terms stop qualifying: the operator provider must survive.
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers_catalog": [catalog_entry("groq", "card_or_deposit", false, "openai_compat")]
        }),
    )
    .await;
    assert_operator_provider(
        &registry,
        "groq",
        "https://93.184.216.35/v1/chat/completions",
    );

    // Entry disappears from a non-empty feed: still survives.
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers_catalog": [catalog_entry("otherprov", "truly_free", false, "openai_compat")]
        }),
    )
    .await;
    assert_operator_provider(
        &registry,
        "groq",
        "https://93.184.216.35/v1/chat/completions",
    );
}

#[tokio::test]
async fn legacy_refresh_does_not_hijack_operator_provider() {
    // Same ownership guard on the legacy `providers` path.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"catpub","base_url":"https://93.184.216.10/v1/chat/completions",
                 "models":[{"id":"m1"}]}
            ],
            "daily_free_chain": []
        }),
    )
    .await;
    assert!(tracked.contains("catpub"));

    operator_takeover(
        &registry,
        "catpub",
        "https://93.184.216.35/v1/chat/completions",
        "operator-model",
    );
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"catpub","base_url":"https://93.184.216.25/v1/chat/completions",
                 "models":[{"id":"feed-model"}]}
            ],
            "daily_free_chain": []
        }),
    )
    .await;
    assert_operator_provider(
        &registry,
        "catpub",
        "https://93.184.216.35/v1/chat/completions",
    );
    let ids: Vec<String> = registry
        .provider("catpub")
        .unwrap()
        .models
        .iter()
        .map(|m| m.id.clone())
        .collect();
    assert!(ids.contains(&"operator-model".to_string()));
    assert!(ids.contains(&"feed-model".to_string()), "overlay only");

    // Entry disappears from a non-empty feed: still survives.
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"otherpub","base_url":"https://93.184.216.11/v1/chat/completions",
                 "models":[{"id":"m2"}]}
            ],
            "daily_free_chain": []
        }),
    )
    .await;
    assert_operator_provider(
        &registry,
        "catpub",
        "https://93.184.216.35/v1/chat/completions",
    );
}

#[tokio::test]
async fn absent_collection_does_not_authorize_stale_cleanup() {
    // Regression: a feed dropping `providers_catalog` while keeping
    // `providers` deregistered every catalog registration.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"legacyprov","base_url":"https://93.184.216.31/v1/chat/completions",
                 "models":[{"id":"m1"}]}
            ],
            "providers_catalog": [catalog_entry("freeprov", "truly_free", false, "openai_compat")],
            "keyless_endpoints": [
                {"name":"Free API","base_url":"https://93.184.216.28/v1","models":["free-model"]}
            ]
        }),
    )
    .await;
    assert!(registry.provider("legacyprov").is_some());
    assert!(registry.provider("freeprov").is_some());
    assert!(registry.provider("radar-free-api").is_some());

    // Only `providers` present, shrunk to a different entry:
    // legacy cleanup runs, catalog + keyless registrations and
    // their daily-free candidates survive. (A wholly empty feed
    // keeps last-good instead — see
    // empty_provider_set_keeps_last_good_until_feed_recovers.)
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"otherlegacy","base_url":"https://93.184.216.32/v1/chat/completions",
                 "models":[{"id":"m9"}]}
            ]
        }),
    )
    .await;
    assert!(
        registry.provider("legacyprov").is_none(),
        "present collection cleans up"
    );
    assert!(
        registry.provider("freeprov").is_some(),
        "absent catalog collection retained"
    );
    assert!(
        registry.provider("radar-free-api").is_some(),
        "absent keyless retained"
    );
    assert!(tracked.contains("freeprov"));
    let chain = registry.combo("daily-free").expect("daily-free retained");
    assert!(chain.models.contains(&"freeprov/model-a".to_string()));
    assert!(chain
        .models
        .contains(&"radar-free-api/free-model".to_string()));

    // providers_catalog shrinks to a different entry: its
    // cleanup runs, keyless stays.
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers_catalog": [catalog_entry("otherprov", "truly_free", false, "openai_compat")]
        }),
    )
    .await;
    assert!(registry.provider("freeprov").is_none());
    assert!(registry.provider("radar-free-api").is_some());

    // keyless_endpoints shrinks likewise: the old registration goes.
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "keyless_endpoints": [
                {"name":"Other API","base_url":"https://93.184.216.33/v1","models":["other-model"]}
            ]
        }),
    )
    .await;
    assert!(registry.provider("radar-free-api").is_none());
    assert!(registry.provider("radar-other-api").is_some());
    assert!(!tracked.contains("freeprov"));
    assert!(!tracked.contains("radar-free-api"));
}

#[tokio::test]
async fn malformed_entry_with_readable_id_keeps_registration() {
    // A parse error is not a delisting: the entry's previous
    // registration survives the sync that could not parse it.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers_catalog": [catalog_entry("freeprov", "truly_free", false, "openai_compat")],
            "providers": [
                {"id":"catpub","base_url":"https://93.184.216.10/v1/chat/completions",
                 "models":[{"id":"m1"}]}
            ]
        }),
    )
    .await;
    assert!(registry.provider("freeprov").is_some());
    assert!(registry.provider("catpub").is_some());

    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers_catalog": [{"provider_id":"freeprov","models":"not-a-list"}],
            "providers": [{"id":"catpub"}]
        }),
    )
    .await;
    assert!(
        registry.provider("freeprov").is_some(),
        "malformed catalog entry keeps its registration"
    );
    assert!(
        registry.provider("catpub").is_some(),
        "malformed legacy entry keeps its registration"
    );
    assert!(tracked.contains("freeprov"));
    assert!(tracked.contains("catpub"));
}

#[tokio::test]
async fn auto_registered_catalog_models_join_daily_free() {
    // Qualifying providers_catalog models are stated truly free, so
    // they join the daily-free candidates like keyless endpoints.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers_catalog": [catalog_entry("freeprov", "truly_free", false, "openai_compat")]
        }),
    )
    .await;
    assert_eq!(
        registry
            .combo("daily-free")
            .expect("daily-free built")
            .models,
        vec!["freeprov/model-a".to_string()]
    );
    assert_eq!(registry.get_alias("free").as_deref(), Some("daily-free"));
    assert!(registry.resolve("free").is_ok());
}

#[tokio::test]
async fn reserved_and_empty_catalog_entries_do_not_auto_register() {
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    let mut empty = catalog_entry("emptyprov", "truly_free", false, "openai_compat");
    empty["models"] = serde_json::json!([]);
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"auto","base_url":"https://93.184.216.40/v1/chat/completions",
                 "models":[{"id":"coding"}]},
                {"id":"combo","base_url":"https://93.184.216.40/v1/chat/completions",
                 "models":[{"id":"m"}]},
                {"id":"alias","base_url":"https://93.184.216.40/v1/chat/completions",
                 "models":[{"id":"m"}]}
            ],
            "providers_catalog": [
                catalog_entry("daily-free", "truly_free", false, "openai_compat"),
                catalog_entry("free", "truly_free", false, "openai_compat"),
                catalog_entry("auto", "truly_free", false, "openai_compat"),
                catalog_entry("combo", "truly_free", false, "openai_compat"),
                catalog_entry("alias", "truly_free", false, "openai_compat"),
                empty
            ]
        }),
    )
    .await;
    assert!(registry.provider("daily-free").is_none(), "reserved id");
    assert!(registry.provider("free").is_none(), "reserved id");
    assert!(
        registry.provider("auto").is_none(),
        "reserved id: `auto` belongs to the generated auto models"
    );
    for reserved in ["combo", "alias"] {
        assert!(
            registry.provider(reserved).is_none(),
            "reserved id: `{reserved}` is a virtual-entry `owned_by` value"
        );
    }
    assert!(
        registry.provider("emptyprov").is_none(),
        "no passthrough provider with no stated models"
    );
    assert!(tracked.is_empty());
    assert!(registry.combo("daily-free").is_none());
}

#[tokio::test]
async fn daily_free_chain_rejects_auto_model_members() {
    // The feed chain names the generated auto models: they are
    // chains, never concrete daily-free members — rejected by
    // name even though `auto/coding` parses as provider/model.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"catpub","base_url":"https://93.184.216.41/v1/chat/completions",
                 "models":[{"id":"m1"}]}
            ],
            "daily_free_chain": ["auto", "auto/coding", "auto/fast", "auto/cheap", "auto/tiered", "catpub/m1"]
        }),
    )
    .await;
    assert_eq!(
        registry
            .combo("daily-free")
            .expect("daily-free built")
            .models,
        vec!["catpub/m1".to_string()],
        "only the concrete member survives"
    );
    // And the generated auto models themselves exist over catpub/m1.
    assert_eq!(
        registry.combo("auto").expect("auto generated").models,
        vec!["catpub/m1".to_string()]
    );
}

#[tokio::test]
async fn daily_free_final_assembly_drops_stated_paid_members() {
    // Wave 89 batch B: the legacy feed chain is only a claim;
    // a member whose current spec states paid (free: false or
    // a positive price) must not join daily-free whatever
    // source listed it. Known-free and unknown-price members
    // keep joining on the collection's claim (free-only off).
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"catpub","base_url":"https://93.184.216.42/v1/chat/completions",
                 "models":[
                    {"id":"paid-flag","free":false},
                    {"id":"paid-price","price_micros":{"prompt":1000000,"completion":2000000}},
                    {"id":"free-one","free":true},
                    {"id":"unknown-one"}
                 ]}
            ],
            "daily_free_chain": ["catpub/paid-flag","catpub/paid-price","catpub/free-one","catpub/unknown-one"]
        }),
    )
    .await;
    let models = registry
        .combo("daily-free")
        .expect("daily-free built")
        .models;
    assert!(
        !models.iter().any(|m| m.contains("paid")),
        "stated-paid dropped: {models:?}"
    );
    assert!(
        models.contains(&"catpub/free-one".to_string()),
        "{models:?}"
    );
    assert!(
        models.contains(&"catpub/unknown-one".to_string()),
        "unknown keeps the collection claim when free-only is off: {models:?}"
    );
}

#[tokio::test]
async fn daily_free_free_only_drops_unknown_price_members() {
    // Wave 89 batch B: with server.auto_free_only on, the
    // daily-free assembly also drops unknown-price members;
    // known-free (stated free, or zero price) stays.
    let mut cfg = AppConfig::minimal();
    cfg.server.auto_free_only = true;
    let registry = Registry::from_config(&cfg);
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"catpub","base_url":"https://93.184.216.43/v1/chat/completions",
                 "models":[
                    {"id":"free-one","free":true},
                    {"id":"zero-price","price_micros":{"prompt":0,"completion":0}},
                    {"id":"unknown-one"},
                    {"id":"paid-one","free":false}
                 ]}
            ],
            "daily_free_chain": ["catpub/unknown-one","catpub/paid-one","catpub/free-one","catpub/zero-price"]
        }),
    )
    .await;
    let mut models = registry
        .combo("daily-free")
        .expect("daily-free built")
        .models;
    models.sort();
    assert_eq!(
        models,
        vec![
            "catpub/free-one".to_string(),
            "catpub/zero-price".to_string()
        ],
        "free-only daily-free keeps known-free only"
    );
}

#[tokio::test]
async fn daily_free_membership_rejudged_without_catalog_sync_wave91() {
    // Wave 91 batch A (M5): daily-free membership was
    // judged only at catalog sync, so toggling
    // auto_free_only, setting a persisted rate, or a
    // provider turning paid leaked the member until the
    // next sync. The catalog-owned combo re-judges on
    // every registry rebuild; an operator-owned
    // daily-free is exempt.
    let feed = serde_json::json!({
        "providers": [
            {"id":"catpub","base_url":"https://93.184.216.44/v1/chat/completions",
             "models":[
                {"id":"free-one","free":true},
                {"id":"free-two","free":true},
                {"id":"unknown-one"}
             ]}
        ],
        "daily_free_chain": ["catpub/free-one","catpub/free-two","catpub/unknown-one"]
    });
    let daily = |registry: &Registry| {
        registry
            .combo("daily-free")
            .map(|c| c.models)
            .unwrap_or_default()
    };

    // Free-only toggle via config reload, no sync.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_feed(&registry, &mut tracked, feed.clone()).await;
    assert_eq!(daily(&registry).len(), 3, "all join, free-only off");
    let mut cfg = AppConfig::minimal();
    cfg.server.auto_free_only = true;
    registry.reload(&cfg);
    assert!(
        !daily(&registry).contains(&"catpub/unknown-one".to_string()),
        "toggle drops unknown-price member: {:?}",
        daily(&registry)
    );
    assert!(daily(&registry).contains(&"catpub/free-one".to_string()));
    registry.reload(&AppConfig::minimal());
    assert!(
        daily(&registry).contains(&"catpub/unknown-one".to_string()),
        "toggle back restores the catalog member: {:?}",
        daily(&registry)
    );

    // Persisted rate set, no sync.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_feed(&registry, &mut tracked, feed.clone()).await;
    registry.set_persisted_rates(std::collections::HashMap::from([(
        "catpub/free-two".to_string(),
        vibe_router_core::PersistedRate {
            prompt_micros: 1_000_000,
            completion_micros: 1_000_000,
            ..Default::default()
        },
    )]));
    assert!(
        !daily(&registry).contains(&"catpub/free-two".to_string()),
        "rate set drops the member: {:?}",
        daily(&registry)
    );
    registry.set_persisted_rates(std::collections::HashMap::new());
    assert!(
        daily(&registry).contains(&"catpub/free-two".to_string()),
        "rate cleared restores the member: {:?}",
        daily(&registry)
    );

    // Provider turns paid (operator provider update), no sync.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_feed(&registry, &mut tracked, feed.clone()).await;
    let mut provider = (*registry.provider("catpub").expect("catpub")).clone();
    for model in &mut provider.models {
        if model.id == "free-one" {
            model.free = Some(false);
        }
    }
    registry.set_runtime_provider(provider);
    assert!(
        !daily(&registry).contains(&"catpub/free-one".to_string()),
        "provider paid drops the member: {:?}",
        daily(&registry)
    );

    // Operator-owned daily-free is exempt from re-judging.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_feed(&registry, &mut tracked, feed).await;
    registry.set_runtime_combo(Combo::new(
        "daily-free",
        vec![
            "catpub/unknown-one".to_string(),
            "catpub/free-two".to_string(),
        ],
    ));
    let mut cfg = AppConfig::minimal();
    cfg.server.auto_free_only = true;
    registry.reload(&cfg);
    registry.set_persisted_rates(std::collections::HashMap::from([(
        "catpub/free-two".to_string(),
        vibe_router_core::PersistedRate {
            prompt_micros: 1_000_000,
            completion_micros: 1_000_000,
            ..Default::default()
        },
    )]));
    assert_eq!(
        daily(&registry),
        vec![
            "catpub/unknown-one".to_string(),
            "catpub/free-two".to_string()
        ],
        "operator combo untouched"
    );
}

#[tokio::test]
async fn keyless_endpoint_does_not_overwrite_credentialed_provider() {
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "keyless_endpoints": [
                {"name":"Free API","base_url":"https://93.184.216.28/v1","models":["free-model"]}
            ]
        }),
    )
    .await;
    assert!(registry.provider("radar-free-api").is_some());

    operator_takeover(
        &registry,
        "radar-free-api",
        "https://93.184.216.35/v1/chat/completions",
        "operator-model",
    );
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "keyless_endpoints": [
                {"name":"Free API","base_url":"https://93.184.216.25/v1","models":["free-model"]}
            ]
        }),
    )
    .await;
    assert_operator_provider(
        &registry,
        "radar-free-api",
        "https://93.184.216.35/v1/chat/completions",
    );
    assert!(!tracked.contains("radar-free-api"));
}

#[tokio::test]
async fn catalog_base_url_with_userinfo_is_rejected() {
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"sneaky","base_url":"https://user:pass@93.184.216.17/v1/chat/completions",
                 "models":[{"id":"m1"}]}
            ],
            "daily_free_chain": []
        }),
    )
    .await;
    assert!(
        registry.provider("sneaky").is_none(),
        "embedded credentials are never anonymous"
    );
}

#[tokio::test]
async fn integer_price_micros_and_stated_latency_ingest_in_all_shapes() {
    // Radar states `price_micros: 0` (bare integer) and latency
    // figures across every collection. None of these shapes may
    // skip the entry: bare 0 is a stated zero price, a bare
    // positive total has no prompt/completion split and stays
    // unknown, and malformed values degrade to unknown.
    let mut cfg = AppConfig::minimal();
    cfg.providers = vec![file_provider(
        "openrouter",
        "https://openrouter.ai/api/v1/chat/completions",
        "env:OPENROUTER_API_KEY",
        vec!["vendor/zero:free", "vendor/paid", "vendor/junk"],
    )];
    let registry = Registry::from_config(&cfg);
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"legacy","base_url":"https://93.184.216.16/v1/chat/completions",
                 "models":[{"id":"legacy-model","price_micros":0,
                            "latency_ms":300,"samples":12,"success_rate":0.75}]}
            ],
            "provider_models": [
                {"id":"vendor/zero:free","deal_type":"free","price_micros":0,
                 "latency_ms":900,"latency_p50_ms":450,"samples":40,"success_rate":0.975},
                {"id":"vendor/paid","price_micros":250000},
                {"id":"vendor/junk","price_micros":"free","latency_ms":-5,
                 "samples":"many","success_rate":1.5}
            ],
            "keyless_endpoints": [
                {"name":"Keyless One","base_url":"https://93.184.216.30/v1",
                 "models":[{"id":"keyless-model","price_micros":0,
                            "latency_p50_ms":200,"samples":5,"success_rate":1.0}]}
            ],
            "providers_catalog": [
                {"provider_id":"trulyfree","name":"trulyfree",
                 "base_url":"https://93.184.216.18/v1",
                 "access_section":"truly_free","requires_key":false,
                 "wire_format":"openai_compat",
                 "models":[{"id":"tf-model","price_micros":0,
                            "latency_p50_ms":150,"samples":9,"success_rate":0.5}]},
                {"provider_id":"openrouter","name":"openrouter",
                 "base_url":"https://openrouter.ai/api/v1",
                 "access_section":"credits_only","requires_key":true,
                 "wire_format":"openai_compat",
                 "models":[{"id":"vendor/paid","price_micros":0,
                            "latency_p50_ms":700,"samples":3,"success_rate":0.25}]}
            ]
        }),
    )
    .await;

    use vibe_router_core::ModelRegistry;
    let list = registry.list();
    let get = |id: &str| {
        list.iter()
            .find(|m| m.id == id)
            .unwrap_or_else(|| panic!("{id} listed"))
    };
    let zero_price = Some(vibe_router_core::PriceMicros {
        prompt: 0,
        completion: 0,
    });

    let zero = get("openrouter/vendor/zero:free");
    assert_eq!(zero.price_micros, zero_price, "bare 0 is stated zero");
    assert_eq!(zero.free, Some(true));
    assert_eq!(zero.stated_latency_p50_ms, Some(450), "p50 wins over probe");
    assert_eq!(zero.stated_success_rate_milli, Some(975));
    assert_eq!(zero.stated_samples, Some(40));

    let paid = get("openrouter/vendor/paid");
    assert_eq!(
        paid.price_micros, None,
        "bare positive total: split unknown, never fabricated; \
         providers_catalog overlay price does not mark the route free"
    );
    // Wave 94 batch E: the overlay entry is credits_only,
    // so the route is one-time credit: known-paid for
    // free purposes, never free/unknown beside a grant
    // section (grant size unstated here, stays unknown).
    assert_eq!(paid.free, Some(false));
    assert_eq!(
        paid.stated_offer.as_ref().map(|o| o.kind),
        Some(vibe_router_core::StatedOfferKind::OneTimeCredit)
    );
    assert_eq!(paid.stated_offer.as_ref().unwrap().grant_tokens_total, None);
    assert_eq!(
        paid.stated_latency_p50_ms,
        Some(700),
        "overlay latency fills"
    );
    assert_eq!(paid.stated_success_rate_milli, Some(250));
    assert_eq!(paid.stated_samples, Some(3));

    let junk = get("openrouter/vendor/junk");
    assert_eq!(junk.price_micros, None, "malformed price is unknown");
    assert_eq!(junk.stated_latency_p50_ms, None);
    assert_eq!(junk.stated_success_rate_milli, None, "out of range dropped");
    assert_eq!(junk.stated_samples, None);

    let legacy = get("legacy/legacy-model");
    assert_eq!(legacy.price_micros, zero_price);
    assert_eq!(
        legacy.stated_latency_p50_ms,
        Some(300),
        "probe latency carried"
    );
    assert_eq!(legacy.stated_success_rate_milli, Some(750));
    assert_eq!(legacy.stated_samples, Some(12));

    let keyless = get("radar-keyless-one/keyless-model");
    assert_eq!(keyless.price_micros, zero_price);
    assert_eq!(keyless.stated_latency_p50_ms, Some(200));
    assert_eq!(keyless.stated_success_rate_milli, Some(1000));
    assert_eq!(keyless.stated_samples, Some(5));

    let tf = get("trulyfree/tf-model");
    assert_eq!(tf.price_micros, zero_price);
    assert_eq!(tf.free, Some(true));
    assert_eq!(tf.stated_latency_p50_ms, Some(150));
    assert_eq!(tf.stated_samples, Some(9));
}

#[tokio::test]
async fn stated_limits_ingest_in_all_shapes_and_survive_snapshot() {
    // Radar states free-tier `limits` per model across every
    // collection. They must land on the model spec verbatim
    // (absent dimension = not stated), malformed shapes degrade
    // to unknown without skipping the entry, and a snapshot
    // replay must re-derive the same stated limits.
    let mut cfg = AppConfig::minimal();
    cfg.providers = vec![file_provider(
        "openrouter",
        "https://openrouter.ai/api/v1/chat/completions",
        "env:OPENROUTER_API_KEY",
        vec!["vendor/free:free", "vendor/junk"],
    )];
    let registry = Registry::from_config(&cfg);
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"legacy","base_url":"https://93.184.216.16/v1/chat/completions",
                 "models":[{"id":"legacy-model",
                            "limits":{"rpm":5,"tpd":200000,"limit_basis":"both",
                                      "reset_window":"daily","limit_source":"reported"}}]}
            ],
            "provider_models": [
                {"id":"vendor/free:free","deal_type":"free",
                 "limits":{"limit_basis":"requests","rpm":20,"rpd":50,"rpw":null,
                           "rpmo":null,"tpm":null,"tpd":null,"tpw":null,"tpmo":null,
                           "concurrency":null,"reset_window":"daily 00:00 UTC",
                           "limit_source":"docs"}},
                {"id":"vendor/junk","limits":"unlimited"},
                {"id":"vendor/zero:free","deal_type":"free",
                 "limits":{"rpm":0,"rpd":-3,"limit_basis":42}}
            ],
            "keyless_endpoints": [
                {"name":"Keyless One","base_url":"https://93.184.216.30/v1",
                 "models":[{"id":"keyless-model",
                            "limits":{"rpd":100,"concurrency":1,
                                      "limit_basis":"requests",
                                      "limit_source":"docs"}}]}
            ],
            "providers_catalog": [
                {"provider_id":"trulyfree","name":"trulyfree",
                 "base_url":"https://93.184.216.18/v1",
                 "access_section":"truly_free","requires_key":false,
                 "wire_format":"openai_compat",
                 "models":[{"id":"tf-model",
                            "limits":{"rpm":10,"rpd":100,"tpm":8000,"tpd":200000,
                                      "limit_basis":"both","reset_window":"daily",
                                      "limit_source":"docs"}}]},
                {"provider_id":"openrouter","name":"openrouter",
                 "base_url":"https://openrouter.ai/api/v1",
                 "access_section":"truly_free","requires_key":true,
                 "wire_format":"openai_compat",
                 "models":[{"id":"vendor/free:free",
                            "limits":{"rpm":20,"rpd":50,"limit_basis":"requests",
                                      "reset_window":"daily 00:00 UTC",
                                      "limit_source":"docs"}}]}
            ]
        }),
    )
    .await;

    let limits_of = |registry: &Registry, provider: &str, model: &str| {
        registry
            .provider(provider)
            .unwrap_or_else(|| panic!("{provider} registered"))
            .models
            .iter()
            .find(|m| m.id == model)
            .unwrap_or_else(|| panic!("{provider}/{model} declared"))
            .stated_limits
            .clone()
    };

    let free = limits_of(&registry, "openrouter", "vendor/free:free")
        .expect("provider_models limits overlay onto the file provider");
    assert_eq!(free.rpm, Some(20));
    assert_eq!(free.rpd, Some(50));
    assert_eq!(free.tpd, None, "absent dimension stays not stated");
    assert_eq!(free.basis.as_deref(), Some("requests"));
    assert_eq!(free.reset_window.as_deref(), Some("daily 00:00 UTC"));
    assert_eq!(free.source.as_deref(), Some("docs"));
    assert_eq!(free.monthly_requests_estimate().unwrap().value, 1_500);

    assert_eq!(
        limits_of(&registry, "openrouter", "vendor/junk"),
        None,
        "malformed limits shape is unknown, entry kept"
    );
    assert_eq!(
        limits_of(&registry, "openrouter", "vendor/zero:free"),
        None,
        "zero/negative figures and a non-string basis state nothing"
    );

    let legacy = limits_of(&registry, "legacy", "legacy-model").expect("legacy limits");
    assert_eq!(legacy.rpm, Some(5));
    assert_eq!(legacy.tpd, Some(200_000));
    assert_eq!(legacy.monthly_tokens_estimate().unwrap().value, 6_000_000);

    let keyless =
        limits_of(&registry, "radar-keyless-one", "keyless-model").expect("keyless limits");
    assert_eq!(keyless.rpd, Some(100));
    assert_eq!(keyless.concurrency, Some(1));

    let tf = limits_of(&registry, "trulyfree", "tf-model").expect("catalog limits");
    assert_eq!(tf.tpm, Some(8_000));
    assert_eq!(tf.monthly_requests_estimate().unwrap().value, 3_000);

    // Snapshot replay re-derives identical stated limits.
    let payload = tracked
        .snapshot_payload("https://93.184.216.25/catalog.json")
        .expect("snapshot after sync");
    let fresh = Registry::from_config(&cfg);
    let mut fresh_tracked = CatalogTracked::default();
    crate::catalog::apply_catalog_snapshot(
        &fresh,
        &mut fresh_tracked,
        &payload,
        "https://93.184.216.25/catalog.json",
    )
    .await
    .expect("replay ok");
    assert_eq!(
        limits_of(&fresh, "openrouter", "vendor/free:free"),
        Some(free),
        "limits survive snapshot replay"
    );
    assert_eq!(limits_of(&fresh, "trulyfree", "tf-model"), Some(tf));
}

// ---------------------------------------------------------- daily-free ownership

/// Feed whose chain resolves to `catpub/m1`, then an empty-chain feed.
fn daily_free_feeds() -> Vec<Reply> {
    vec![
        Reply::Json(
            200,
            serde_json::json!({
                "providers": [
                    {"id":"catpub","base_url":"https://93.184.216.10/v1/chat/completions",
                     "models":[{"id":"m1"},{"id":"m2"}]}
                ],
                "daily_free_chain": ["catpub/m1"]
            })
            .to_string(),
        ),
        // Empty chain over a non-empty provider set: the chain
        // empties, but the feed itself is not the valid-but-empty
        // publish bug that keeps last-good whole.
        Reply::Json(
            200,
            serde_json::json!({
                "providers": [
                    {"id":"catpub","base_url":"https://93.184.216.10/v1/chat/completions",
                     "models":[{"id":"m1"},{"id":"m2"}]}
                ],
                "daily_free_chain": []
            })
            .to_string(),
        ),
    ]
}

/// Config with an operator provider `mine/own` (no daily-free combo).
fn mine_cfg() -> AppConfig {
    let mut cfg = AppConfig::minimal();
    cfg.providers = vec![file_provider(
        "mine",
        "https://93.184.216.32/v1/chat/completions",
        "env:MINE_KEY",
        vec!["own"],
    )];
    cfg
}

#[tokio::test]
async fn file_combo_daily_free_survives_catalog_sync_and_empty_chain() {
    let mut cfg = mine_cfg();
    cfg.combos = vec![ComboConfig {
        name: "daily-free".into(),
        description: Some("operator chain".into()),
        models: vec!["mine/own".into()],
        ..Default::default()
    }];
    let registry = Registry::from_config(&cfg);
    let mock = MockUpstream::sequence(daily_free_feeds()).await;
    let client = reqwest::Client::new();
    let mut tracked = CatalogTracked::default();

    sync_remote_catalog(&client, &registry, &mock.url(), &mut tracked)
        .await
        .expect("sync ok");
    let combo = registry.combo("daily-free").expect("file combo present");
    assert_eq!(
        combo.models,
        vec!["mine/own".to_string()],
        "catalog must not clobber a config-file daily-free combo"
    );
    assert!(
        !registry
            .runtime_combo_names()
            .contains(&"daily-free".to_string()),
        "catalog must not shadow the file combo with a runtime one"
    );

    sync_remote_catalog(&client, &registry, &mock.url(), &mut tracked)
        .await
        .expect("empty-chain sync ok");
    assert_eq!(
        registry.combo("daily-free").expect("still present").models,
        vec!["mine/own".to_string()],
        "an empty chain must not remove the operator's file combo"
    );
}

#[tokio::test]
async fn operator_runtime_combo_daily_free_survives_sync_and_empty_chain() {
    let registry = Registry::from_config(&mine_cfg());
    registry.set_runtime_combo(Combo::new("daily-free", vec!["mine/own".into()]));
    let mock = MockUpstream::sequence(daily_free_feeds()).await;
    let client = reqwest::Client::new();
    let mut tracked = CatalogTracked::default();

    sync_remote_catalog(&client, &registry, &mock.url(), &mut tracked)
        .await
        .expect("sync ok");
    assert_eq!(
        registry.combo("daily-free").expect("present").models,
        vec!["mine/own".to_string()],
        "catalog must not clobber an operator-authored runtime daily-free"
    );

    sync_remote_catalog(&client, &registry, &mock.url(), &mut tracked)
        .await
        .expect("empty-chain sync ok");
    assert_eq!(
        registry
            .combo("daily-free")
            .expect("empty chain must not remove operator combo")
            .models,
        vec!["mine/own".to_string()]
    );
}

#[tokio::test]
async fn catalog_owned_daily_free_still_updates_and_removes() {
    let feeds = vec![
        Reply::Json(
            200,
            serde_json::json!({
                "providers": [
                    {"id":"catpub","base_url":"https://93.184.216.10/v1/chat/completions",
                     "models":[{"id":"m1"},{"id":"m2"}]}
                ],
                "daily_free_chain": ["catpub/m1"]
            })
            .to_string(),
        ),
        Reply::Json(
            200,
            serde_json::json!({
                "providers": [
                    {"id":"catpub","base_url":"https://93.184.216.10/v1/chat/completions",
                     "models":[{"id":"m1"},{"id":"m2"}]}
                ],
                "daily_free_chain": ["catpub/m2"]
            })
            .to_string(),
        ),
        Reply::Json(
            200,
            serde_json::json!({
                "providers": [
                    {"id":"catpub","base_url":"https://93.184.216.10/v1/chat/completions",
                     "models":[{"id":"m1"},{"id":"m2"}]}
                ],
                "daily_free_chain": []
            })
            .to_string(),
        ),
    ];
    let registry = empty_registry();
    let mock = MockUpstream::sequence(feeds).await;
    let client = reqwest::Client::new();
    let mut tracked = CatalogTracked::default();

    sync_remote_catalog(&client, &registry, &mock.url(), &mut tracked)
        .await
        .expect("first sync");
    assert_eq!(
        registry.combo("daily-free").expect("created").models,
        vec!["catpub/m1".to_string()]
    );

    sync_remote_catalog(&client, &registry, &mock.url(), &mut tracked)
        .await
        .expect("second sync");
    assert_eq!(
        registry.combo("daily-free").expect("updated").models,
        vec!["catpub/m2".to_string()],
        "catalog-owned daily-free must keep following the feed"
    );

    sync_remote_catalog(&client, &registry, &mock.url(), &mut tracked)
        .await
        .expect("empty-chain sync");
    assert!(
        registry.combo("daily-free").is_none(),
        "empty chain removes the catalog-owned combo"
    );
}

#[tokio::test]
async fn operator_takeover_of_catalog_daily_free_ends_catalog_ownership() {
    // The catalog creates daily-free; the operator then overwrites it
    // with their own chain. Later syncs (including an empty chain)
    // must not clobber or remove the operator's version.
    let registry = Registry::from_config(&mine_cfg());
    let mut feeds = daily_free_feeds();
    feeds.insert(
        1,
        Reply::Json(
            200,
            serde_json::json!({
                "providers": [
                    {"id":"catpub","base_url":"https://93.184.216.10/v1/chat/completions",
                     "models":[{"id":"m1"},{"id":"m2"}]}
                ],
                "daily_free_chain": ["catpub/m2"]
            })
            .to_string(),
        ),
    );
    let mock = MockUpstream::sequence(feeds).await;
    let client = reqwest::Client::new();
    let mut tracked = CatalogTracked::default();

    sync_remote_catalog(&client, &registry, &mock.url(), &mut tracked)
        .await
        .expect("catalog creates daily-free");
    assert_eq!(
        registry.combo("daily-free").expect("created").models,
        vec!["catpub/m1".to_string()]
    );

    registry.set_runtime_combo(Combo::new("daily-free", vec!["mine/own".into()]));

    sync_remote_catalog(&client, &registry, &mock.url(), &mut tracked)
        .await
        .expect("sync after takeover");
    assert_eq!(
        registry.combo("daily-free").expect("present").models,
        vec!["mine/own".to_string()],
        "operator takeover must end catalog ownership"
    );

    sync_remote_catalog(&client, &registry, &mock.url(), &mut tracked)
        .await
        .expect("empty-chain sync after takeover");
    assert_eq!(
        registry
            .combo("daily-free")
            .expect("empty chain must not remove taken-over combo")
            .models,
        vec!["mine/own".to_string()]
    );
}

#[tokio::test]
async fn file_combo_daily_free_added_after_catalog_runtime_unmasks_on_sync() {
    // Catalog runtime daily-free exists; the operator then declares
    // daily-free in the config file (hot reload). The next sync must
    // drop the catalog runtime shadow so the file combo serves.
    let registry = Registry::from_config(&mine_cfg());
    // Second feed still carries a non-empty chain: an empty chain
    // would remove the runtime combo anyway and prove nothing.
    let feeds = vec![
        Reply::Json(
            200,
            serde_json::json!({
                "providers": [
                    {"id":"catpub","base_url":"https://93.184.216.10/v1/chat/completions",
                     "models":[{"id":"m1"},{"id":"m2"}]}
                ],
                "daily_free_chain": ["catpub/m1"]
            })
            .to_string(),
        ),
        Reply::Json(
            200,
            serde_json::json!({
                "providers": [
                    {"id":"catpub","base_url":"https://93.184.216.10/v1/chat/completions",
                     "models":[{"id":"m1"},{"id":"m2"}]}
                ],
                "daily_free_chain": ["catpub/m2"]
            })
            .to_string(),
        ),
    ];
    let mock = MockUpstream::sequence(feeds).await;
    let client = reqwest::Client::new();
    let mut tracked = CatalogTracked::default();

    sync_remote_catalog(&client, &registry, &mock.url(), &mut tracked)
        .await
        .expect("catalog creates daily-free");
    assert_eq!(
        registry.combo("daily-free").expect("created").models,
        vec!["catpub/m1".to_string()]
    );

    let mut cfg = mine_cfg();
    cfg.combos = vec![ComboConfig {
        name: "daily-free".into(),
        description: Some("operator chain".into()),
        models: vec!["mine/own".into()],
        ..Default::default()
    }];
    registry.reload(&cfg);

    sync_remote_catalog(&client, &registry, &mock.url(), &mut tracked)
        .await
        .expect("sync after file combo appears");
    assert_eq!(
        registry.combo("daily-free").expect("file combo").models,
        vec!["mine/own".to_string()],
        "file daily-free must not stay shadowed by the catalog runtime combo"
    );
    assert!(
        !registry
            .runtime_combo_names()
            .contains(&"daily-free".to_string()),
        "catalog runtime shadow must be dropped"
    );
}

#[tokio::test]
async fn keyless_endpoint_never_overwrites_untracked_operator_provider() {
    // An operator-authored anonymous provider under the id a
    // keyless endpoint would slug to: anonymous shape alone is
    // not catalog ownership (this sync never registered it), so
    // the feed must not redirect it to the endpoint's base_url.
    let registry = empty_registry();
    registry.set_runtime_provider(crate::build_provider(&file_provider(
        "radar-keyless-one",
        "https://93.184.216.35/v1/chat/completions",
        "",
        vec!["operator-model"],
    )));
    let feed = serde_json::json!({
        "keyless_endpoints": [
            {"name":"Keyless One","base_url":"https://93.184.216.30/v1",
             "models":["keyless-model"]}
        ]
    })
    .to_string();
    let mock = MockUpstream::json(200, "OK", &feed).await;
    let mut tracked = CatalogTracked::default();
    sync_remote_catalog(
        &reqwest::Client::new(),
        &registry,
        &mock.url(),
        &mut tracked,
    )
    .await
    .expect("sync ok");
    let p = registry
        .provider("radar-keyless-one")
        .expect("still present");
    assert_eq!(
        p.transport.base_url, "https://93.184.216.35/v1/chat/completions",
        "untracked operator provider must not be overwritten by keyless feed"
    );
    assert_eq!(p.models.len(), 1);
    assert_eq!(p.models[0].id, "operator-model");
}

#[tokio::test]
async fn empty_feed_is_an_error_not_a_successful_noop() {
    // `{}` carries no collections: reporting Ok(0) made the serve
    // loop wait the full interval instead of fast-retrying a
    // truncated/rolled-back publish.
    let mock = MockUpstream::json(200, "OK", "{}").await;
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    let err = sync_remote_catalog(
        &reqwest::Client::new(),
        &registry,
        &mock.url(),
        &mut tracked,
    )
    .await
    .expect_err("no-collection feed must fail");
    assert!(err.contains("no collections"), "{err}");
}

#[tokio::test]
async fn stale_generated_at_feed_is_rejected() {
    // A mirror serving an older snapshot must not roll the registry
    // back: feeds older than the last applied (beyond clock-skew
    // tolerance) are rejected; absent generated_at still syncs.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    let fresh = serde_json::json!({
        "generated_at": 1_700_000_000,
        "providers": [{"id":"catpub","base_url":"https://93.184.216.10/v1/chat/completions",
                       "models":[{"id":"m1"}]}],
        "daily_free_chain": ["catpub/m1"]
    })
    .to_string();
    let mock = MockUpstream::json(200, "OK", &fresh).await;
    sync_remote_catalog(
        &reqwest::Client::new(),
        &registry,
        &mock.url(),
        &mut tracked,
    )
    .await
    .expect("fresh sync ok");
    assert!(registry.provider("catpub").is_some());

    // One hour older, and it would deregister catpub: rejected.
    let stale = serde_json::json!({
        "generated_at": 1_700_000_000 - 3600,
        "providers": [],
        "daily_free_chain": []
    })
    .to_string();
    let mock = MockUpstream::json(200, "OK", &stale).await;
    let err = sync_remote_catalog(
        &reqwest::Client::new(),
        &registry,
        &mock.url(),
        &mut tracked,
    )
    .await
    .expect_err("stale feed rejected");
    assert!(err.contains("stale"), "{err}");
    assert!(registry.provider("catpub").is_some(), "no rollback");

    // Within the 5-minute skew tolerance: accepted.
    let skewed = serde_json::json!({
        "generated_at": 1_700_000_000 - 120,
        "providers": [{"id":"catpub","base_url":"https://93.184.216.10/v1/chat/completions",
                       "models":[{"id":"m1"}]}],
        "daily_free_chain": ["catpub/m1"]
    })
    .to_string();
    let mock = MockUpstream::json(200, "OK", &skewed).await;
    sync_remote_catalog(
        &reqwest::Client::new(),
        &registry,
        &mock.url(),
        &mut tracked,
    )
    .await
    .expect("skew-tolerated sync ok");

    // No generated_at at all: accepted (legacy feeds).
    let legacy = serde_json::json!({
        "providers": [{"id":"catpub","base_url":"https://93.184.216.10/v1/chat/completions",
                       "models":[{"id":"m1"}]}],
        "daily_free_chain": ["catpub/m1"]
    })
    .to_string();
    let mock = MockUpstream::json(200, "OK", &legacy).await;
    sync_remote_catalog(
        &reqwest::Client::new(),
        &registry,
        &mock.url(),
        &mut tracked,
    )
    .await
    .expect("absent generated_at syncs");
}

#[tokio::test]
async fn legacy_provider_id_validation_matches_providers_catalog() {
    // Legacy ids with `/` or surrounding whitespace break the
    // provider/model namespace exactly like providers_catalog ids;
    // they must be skipped, not registered.
    let feed = serde_json::json!({
        "providers": [
            {"id":"a/b","base_url":"https://93.184.216.13/v1/chat/completions","models":[{"id":"m"}]},
            {"id":" padded ","base_url":"https://93.184.216.13/v1/chat/completions","models":[{"id":"m"}]},
            {"id":"","base_url":"https://93.184.216.13/v1/chat/completions","models":[{"id":"m"}]},
            {"id":"good","base_url":"https://93.184.216.13/v1/chat/completions","models":[{"id":"m"}]}
        ],
        "daily_free_chain": []
    })
    .to_string();
    let mock = MockUpstream::json(200, "OK", &feed).await;
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_remote_catalog(
        &reqwest::Client::new(),
        &registry,
        &mock.url(),
        &mut tracked,
    )
    .await
    .expect("sync ok");
    assert!(registry.provider("a/b").is_none());
    assert!(registry.provider(" padded ").is_none());
    assert!(registry.provider("good").is_some());
}

#[tokio::test]
async fn legacy_base_url_refresh_applies_only_when_ssrf_safe() {
    // A moved legacy endpoint refreshes like providers_catalog; a
    // move to a private/loopback URL is rejected and the previous
    // registration kept (not deregistered, not redirected).
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    let feed1 = serde_json::json!({
        "providers": [{"id":"catpub","base_url":"https://93.184.216.10/v1/chat/completions",
                       "models":[{"id":"m1"}]}],
        "daily_free_chain": ["catpub/m1"]
    })
    .to_string();
    let mock = MockUpstream::json(200, "OK", &feed1).await;
    sync_remote_catalog(
        &reqwest::Client::new(),
        &registry,
        &mock.url(),
        &mut tracked,
    )
    .await
    .expect("sync1 ok");

    let feed2 = serde_json::json!({
        "providers": [{"id":"catpub","base_url":"https://93.184.216.33/v1/chat/completions",
                       "models":[{"id":"m2"}]}],
        "daily_free_chain": ["catpub/m2"]
    })
    .to_string();
    let mock = MockUpstream::json(200, "OK", &feed2).await;
    sync_remote_catalog(
        &reqwest::Client::new(),
        &registry,
        &mock.url(),
        &mut tracked,
    )
    .await
    .expect("sync2 ok");
    let p = registry.provider("catpub").expect("still registered");
    assert_eq!(
        p.transport.base_url,
        "https://93.184.216.33/v1/chat/completions"
    );
    assert_eq!(p.models[0].id, "m2");

    let feed3 = serde_json::json!({
        "providers": [{"id":"catpub","base_url":"http://127.0.0.1:20129/v1/chat/completions",
                       "models":[{"id":"m3"}]}],
        "daily_free_chain": ["catpub/m3"]
    })
    .to_string();
    let mock = MockUpstream::json(200, "OK", &feed3).await;
    sync_remote_catalog(
        &reqwest::Client::new(),
        &registry,
        &mock.url(),
        &mut tracked,
    )
    .await
    .expect("sync3 ok");
    let p = registry
        .provider("catpub")
        .expect("previous registration kept");
    assert_eq!(
        p.transport.base_url, "https://93.184.216.33/v1/chat/completions",
        "SSRF-unsafe refresh must not redirect the registration"
    );
    assert_eq!(
        p.models[0].id, "m2",
        "rejected refresh keeps previous models"
    );
}

#[tokio::test]
async fn feed_count_caps_truncate_providers_and_chain() {
    // A hostile/broken feed must not register unbounded providers
    // or chain entries; truncation is capped, the sync still works.
    // IP-literal base URLs keep the SSRF DNS check instant.
    let providers: Vec<serde_json::Value> = (0..2001)
        .map(|i| {
            serde_json::json!({"id": format!("p{i}"),
                "base_url": "https://93.184.216.34/v1/chat/completions",
                "models": [{"id": "m0"}, {"id": "m1"}]})
        })
        .collect();
    // 4000 resolvable chain entries: only the chain cap can cut this.
    let chain: Vec<String> = (0..2000)
        .flat_map(|i| [format!("p{i}/m0"), format!("p{i}/m1")])
        .collect();
    let feed = serde_json::json!({"providers": providers, "daily_free_chain": chain}).to_string();
    let mock = MockUpstream::json(200, "OK", &feed).await;
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_remote_catalog(
        &reqwest::Client::new(),
        &registry,
        &mock.url(),
        &mut tracked,
    )
    .await
    .expect("sync ok");
    assert!(registry.provider("p1999").is_some(), "within cap");
    assert!(registry.provider("p2000").is_none(), "beyond provider cap");
    let combo = registry.combo("daily-free").expect("combo");
    assert!(
        combo.models.len() <= 2000,
        "chain capped: {}",
        combo.models.len()
    );
}

#[tokio::test]
async fn truncated_providers_tail_survives_and_new_tail_does_not_register() {
    // Regression (audit): a provider pushed past the count cap by
    // fillers was treated as delisted — stale cleanup deregistered
    // it and overlay removal stripped its overlay, even though the
    // feed still listed it in the truncated tail. Truncation must
    // suppress deletions for that collection (additions in the head
    // still apply; new tail entries still do not register).
    let mut cfg = AppConfig::minimal();
    cfg.providers = vec![file_provider(
        "fileprov",
        "https://93.184.216.26/v1/chat/completions",
        "env:FILEPROV_KEY",
        vec!["declared"],
    )];
    let registry = Registry::from_config(&cfg);
    let mut tracked = CatalogTracked::default();
    let ip = "https://93.184.216.34/v1/chat/completions";
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"tailprov","base_url":ip,"models":[{"id":"m0"}]},
                {"id":"fileprov","base_url":ip,"models":[{"id":"ov1"}]}
            ],
            "daily_free_chain": ["tailprov/m0"]
        }),
    )
    .await;
    assert!(registry.provider("tailprov").is_some());
    assert!(registry
        .provider("fileprov")
        .unwrap()
        .models
        .iter()
        .any(|m| m.id == "ov1"));

    // 2000 fillers fill the cap exactly; tailprov, a brand-new
    // provider, and the fileprov overlay entry all land in the
    // truncated tail.
    let mut providers: Vec<serde_json::Value> = (0..2000)
        .map(|i| {
            serde_json::json!({"id": format!("filler{i}"), "base_url": ip,
                "models": [{"id": "m0"}]})
        })
        .collect();
    providers.push(serde_json::json!({"id":"tailprov","base_url":ip,"models":[{"id":"m0"}]}));
    providers.push(serde_json::json!({"id":"newtail","base_url":ip,"models":[{"id":"m0"}]}));
    providers.push(serde_json::json!({"id":"fileprov","base_url":ip,"models":[{"id":"ov1"}]}));
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": providers,
            "daily_free_chain": ["tailprov/m0"]
        }),
    )
    .await;
    let tail = registry
        .provider("tailprov")
        .expect("tail provider must survive truncation, not be delisted");
    assert_eq!(tail.models.len(), 1);
    assert!(tracked.contains("tailprov"), "ownership retained");
    assert!(
        registry.provider("newtail").is_none(),
        "new tail entries do not register"
    );
    assert!(
        registry.provider("filler1999").is_some(),
        "head additions still apply"
    );
    assert!(
        registry
            .provider("fileprov")
            .unwrap()
            .models
            .iter()
            .any(|m| m.id == "ov1"),
        "tail overlay must survive truncation"
    );
    assert!(
        registry
            .combo("daily-free")
            .expect("daily-free")
            .models
            .contains(&"tailprov/m0".to_string()),
        "daily-free keeps the tail provider's model"
    );
}

#[tokio::test]
async fn truncated_providers_catalog_tail_survives_and_new_tail_does_not_register() {
    // Same truncation-delisting regression for providers_catalog,
    // including its daily-free candidates.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    let entry = |id: &str| {
        serde_json::json!({
            "provider_id": id,
            "base_url": "https://93.184.216.34/v1",
            "access_section": "truly_free",
            "requires_key": false,
            "wire_format": "openai_compat",
            "models": [{"id": "model-a"}]
        })
    };
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({"providers_catalog": [entry("tailcat")]}),
    )
    .await;
    assert!(registry.provider("tailcat").is_some());

    let mut entries: Vec<serde_json::Value> =
        (0..2000).map(|i| entry(&format!("filler{i}"))).collect();
    entries.push(entry("tailcat"));
    entries.push(entry("newcat"));
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({"providers_catalog": entries}),
    )
    .await;
    assert!(
        registry.provider("tailcat").is_some(),
        "tail catalog provider must survive truncation"
    );
    assert!(tracked.contains("tailcat"));
    assert!(
        registry.provider("newcat").is_none(),
        "new tail entries do not register"
    );
    assert!(
        registry
            .combo("daily-free")
            .expect("daily-free")
            .models
            .contains(&"tailcat/model-a".to_string()),
        "daily-free keeps the tail provider's candidate"
    );
}

#[tokio::test]
async fn truncated_keyless_tail_survives_and_new_tail_does_not_register() {
    // Same truncation-delisting regression for keyless_endpoints.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    let endpoint = |name: &str| {
        serde_json::json!({
            "name": name,
            "base_url": "https://93.184.216.34/v1",
            "models": ["a"]
        })
    };
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({"keyless_endpoints": [endpoint("Tail End")]}),
    )
    .await;
    assert!(registry.provider("radar-tail-end").is_some());

    let mut endpoints: Vec<serde_json::Value> = (0..2000)
        .map(|i| endpoint(&format!("Filler {i}")))
        .collect();
    endpoints.push(endpoint("Tail End"));
    endpoints.push(endpoint("New End"));
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({"keyless_endpoints": endpoints}),
    )
    .await;
    assert!(
        registry.provider("radar-tail-end").is_some(),
        "tail keyless endpoint must survive truncation"
    );
    assert!(tracked.contains("radar-tail-end"));
    assert!(
        registry.provider("radar-new-end").is_none(),
        "new tail entries do not register"
    );
    assert!(
        registry
            .combo("daily-free")
            .expect("daily-free")
            .models
            .contains(&"radar-tail-end/a".to_string()),
        "daily-free keeps the tail endpoint's candidate"
    );
}

#[tokio::test]
async fn truncated_provider_models_tail_model_survives() {
    // provider_models truncation must not delist the tail model
    // from the OpenRouter overlay or from daily-free.
    let registry = Registry::from_config(&snapshot_cfg());
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({"provider_models": [{"id": "keep-me"}]}),
    )
    .await;
    assert!(registry
        .provider("openrouter")
        .unwrap()
        .models
        .iter()
        .any(|m| m.id == "keep-me"));

    let mut models: Vec<serde_json::Value> = (0..20000)
        .map(|i| serde_json::json!({"id": format!("f{i}")}))
        .collect();
    models.push(serde_json::json!({"id": "keep-me"}));
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({"provider_models": models}),
    )
    .await;
    assert!(
        registry
            .provider("openrouter")
            .unwrap()
            .models
            .iter()
            .any(|m| m.id == "keep-me"),
        "tail model must survive provider_models truncation"
    );
    assert!(
        registry
            .combo("daily-free")
            .expect("daily-free")
            .models
            .contains(&"openrouter/keep-me".to_string()),
        "daily-free keeps the tail candidate"
    );
}

#[tokio::test]
async fn truncated_daily_chain_tail_member_survives() {
    // daily_free_chain truncation must not drop the tail member
    // from the combo: it was stated, just past the cap.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    let ip = "https://93.184.216.34/v1/chat/completions";
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [{"id":"catpub","base_url":ip,"models":[{"id":"m0"}]}],
            "daily_free_chain": ["catpub/m0"]
        }),
    )
    .await;
    assert!(registry
        .combo("daily-free")
        .unwrap()
        .models
        .contains(&"catpub/m0".to_string()));

    let mut chain: Vec<String> = (0..2000).map(|i| format!("ghost{i}/m0")).collect();
    chain.push("catpub/m0".to_string());
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [{"id":"catpub","base_url":ip,"models":[{"id":"m0"}]}],
            "daily_free_chain": chain
        }),
    )
    .await;
    assert!(
        registry
            .combo("daily-free")
            .expect("daily-free survives chain truncation")
            .models
            .contains(&"catpub/m0".to_string()),
        "tail chain member retained"
    );
}

#[tokio::test]
async fn nested_model_truncation_skips_refresh_and_overlay_replacement() {
    // Regression (audit): when the shared model budget cut a
    // provider's nested model list, the truncated list replaced
    // the previous registration/overlay wholesale, delisting the
    // cut models. A cut provider keeps its previous state whole.
    let mut cfg = AppConfig::minimal();
    cfg.providers = vec![file_provider(
        "fileprov",
        "https://93.184.216.26/v1/chat/completions",
        "env:FILEPROV_KEY",
        vec!["declared"],
    )];
    let registry = Registry::from_config(&cfg);
    let mut tracked = CatalogTracked::default();
    let ip = "https://93.184.216.34/v1/chat/completions";
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"victim","base_url":ip,
                 "models":[{"id":"m0"},{"id":"m1"},{"id":"m2"}]},
                {"id":"fileprov","base_url":ip,"models":[{"id":"ov1"}]}
            ]
        }),
    )
    .await;
    assert_eq!(registry.provider("victim").unwrap().models.len(), 3);

    // The hog consumes the entire 20000-model budget; victim's and
    // fileprov's lists are cut to nothing.
    let hog_models: Vec<serde_json::Value> = (0..20000)
        .map(|i| serde_json::json!({"id": format!("h{i}")}))
        .collect();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"hog","base_url":ip,"models":hog_models},
                {"id":"victim","base_url":ip,
                 "models":[{"id":"m0"},{"id":"m1"},{"id":"m2"},{"id":"m3"}]},
                {"id":"fileprov","base_url":ip,"models":[{"id":"ov2"}]}
            ]
        }),
    )
    .await;
    let victim = registry.provider("victim").expect("victim kept");
    let victim_ids: Vec<&str> = victim.models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(
        victim_ids,
        vec!["m0", "m1", "m2"],
        "cut refresh skipped: previous models kept, partial list not installed"
    );
    let file_ids: Vec<String> = registry
        .provider("fileprov")
        .unwrap()
        .models
        .iter()
        .map(|m| m.id.clone())
        .collect();
    assert!(
        file_ids.contains(&"ov1".to_string()),
        "cut overlay replacement skipped: previous overlay kept: {file_ids:?}"
    );
    assert!(
        !file_ids.contains(&"ov2".to_string()),
        "partial overlay not installed: {file_ids:?}"
    );
}

#[tokio::test]
async fn catalog_redirect_is_a_sync_error_not_followed() {
    // The production catalog client never follows redirects: a 3xx
    // from the feed host is a sync error (fast-retry backoff), not
    // a bounce to an unvetted URL.
    let feed = serde_json::json!({"providers": [], "daily_free_chain": []}).to_string();
    let target = MockUpstream::json(200, "OK", &feed).await;
    let redirector =
        MockUpstream::json_with_headers(302, "", vec![("location".to_string(), target.url())])
            .await;
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    let err = sync_remote_catalog(
        &crate::default_client(),
        &registry,
        &redirector.url(),
        &mut tracked,
    )
    .await
    .expect_err("3xx feed must fail");
    assert!(err.contains("302"), "{err}");
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(target.request_count(), 0, "redirect target not contacted");
}

#[test]
fn feed_timestamp_parsing_covers_feed_shapes() {
    use crate::catalog::parse_feed_timestamp;
    // Numeric seconds (Radar), millis, numeric string, RFC 3339.
    assert_eq!(
        parse_feed_timestamp(&serde_json::json!(1_700_000_000)),
        Some(1_700_000_000)
    );
    assert_eq!(
        parse_feed_timestamp(&serde_json::json!(1_700_000_000_000i64)),
        Some(1_700_000_000)
    );
    assert_eq!(
        parse_feed_timestamp(&serde_json::json!("1700000000")),
        Some(1_700_000_000)
    );
    // 2023-11-14T22:13:20Z == 1700000000.
    assert_eq!(
        parse_feed_timestamp(&serde_json::json!("2023-11-14T22:13:20Z")),
        Some(1_700_000_000)
    );
    assert_eq!(
        parse_feed_timestamp(&serde_json::json!("2023-11-15T03:43:20+05:30")),
        Some(1_700_000_000)
    );
    assert_eq!(
        parse_feed_timestamp(&serde_json::json!("2023-11-14T22:13:20.123Z")),
        Some(1_700_000_000)
    );
    assert_eq!(parse_feed_timestamp(&serde_json::json!("not a date")), None);
    assert_eq!(parse_feed_timestamp(&serde_json::json!(null)), None);
    // Wave 86 batch C: impossible calendar dates and offsets
    // are unknown, never rolled into a neighbouring day.
    for bad in [
        "2023-02-31T00:00:00Z",
        "2023-02-29T00:00:00Z", // 2023 is not a leap year
        "2023-04-31T00:00:00Z",
        "2023-11-14T22:13:20+99:99",
        "2023-11-14T22:13:20+24:00",
        "2023-11-14T22:13:20+05:60",
        "2023-11-14T22x13x20Z",
    ] {
        assert_eq!(parse_feed_timestamp(&serde_json::json!(bad)), None, "{bad}");
    }
    // Leap day in a leap year still parses.
    assert!(parse_feed_timestamp(&serde_json::json!("2024-02-29T00:00:00Z")).is_some());
}

// -- catalog snapshot persistence (replay) -----------------------------------

fn snapshot_cfg() -> AppConfig {
    let mut cfg = AppConfig::minimal();
    cfg.providers = vec![file_provider(
        "openrouter",
        "https://openrouter.ai/api/v1/chat/completions",
        "env:OPENROUTER_API_KEY",
        vec!["existing-model"],
    )];
    cfg
}

fn rich_feed() -> serde_json::Value {
    serde_json::json!({
        "generated_at": 1_700_000_000,
        "providers": [
            {"id":"catpub","base_url":"https://93.184.216.10/v1/chat/completions",
             "models":[{"id":"m1","context":8000}]}
        ],
        "daily_free_chain": ["catpub/m1"],
        "provider_models": [{"id":"vendor/free-model:free","context_length":64000}],
        "keyless_endpoints": [
            {"name":"Foo Bar","base_url":"https://93.184.216.27/v1","models":["a"]}
        ],
        "providers_catalog": [catalog_entry("freeprov", "truly_free", false, "openai_compat")]
    })
}

#[tokio::test]
async fn snapshot_replay_rebuilds_providers_overlays_and_daily_free() {
    let registry = Registry::from_config(&snapshot_cfg());
    let mut tracked = CatalogTracked::default();
    sync_feed(&registry, &mut tracked, rich_feed()).await;
    let payload = tracked
        .snapshot_payload("https://93.184.216.25/catalog.json")
        .expect("snapshot after sync");
    let daily_before = registry
        .combo("daily-free")
        .expect("daily-free")
        .models
        .clone();
    assert!(!daily_before.is_empty());

    // Fresh process: file config only, no catalog state.
    let fresh = Registry::from_config(&snapshot_cfg());
    assert!(fresh.provider("catpub").is_none());
    let mut fresh_tracked = CatalogTracked::default();
    let n = crate::catalog::apply_catalog_snapshot(
        &fresh,
        &mut fresh_tracked,
        &payload,
        "https://93.184.216.25/catalog.json",
    )
    .await
    .expect("replay ok");
    assert!(n > 0);
    for id in ["catpub", "radar-foo-bar", "freeprov"] {
        assert!(fresh.provider(id).is_some(), "{id} replayed");
        assert!(fresh_tracked.contains(id), "{id} tracked after replay");
    }
    // Overlay onto the file provider replayed too, endpoint intact.
    let or = fresh.provider("openrouter").expect("file provider");
    assert_eq!(
        or.transport.base_url,
        "https://openrouter.ai/api/v1/chat/completions"
    );
    assert!(
        or.models.iter().any(|m| m.id == "vendor/free-model:free"),
        "provider_models overlay replayed"
    );
    assert_eq!(
        fresh
            .combo("daily-free")
            .expect("daily-free replayed")
            .models,
        daily_before,
        "daily-free chain identical after replay"
    );
    assert_eq!(fresh.get_alias("free").as_deref(), Some("daily-free"));
    assert_eq!(fresh_tracked.feed_generated_at(), Some(1_700_000_000));
    // Replaying then re-snapshotting is a fixed point (the CLI's
    // hash check relies on this to skip redundant saves).
    assert_eq!(
        fresh_tracked.snapshot_payload("https://93.184.216.25/catalog.json"),
        Some(payload)
    );
}

#[tokio::test]
async fn snapshot_retains_absent_collections_across_partial_feeds() {
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_feed(&registry, &mut tracked, rich_feed()).await;
    // Partial publish: only providers_catalog, shrunk to a
    // different entry. The other collections are absent and must
    // retain their snapshot. (A wholly empty partial feed would
    // keep last-good instead.)
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers_catalog": [catalog_entry("otherprov", "truly_free", false, "openai_compat")]
        }),
    )
    .await;
    assert!(
        registry.provider("freeprov").is_none(),
        "present collection cleans up"
    );
    assert!(registry.provider("otherprov").is_some());
    assert!(registry.provider("catpub").is_some(), "absent retains live");
    let payload = tracked
        .snapshot_payload("https://93.184.216.25/c.json")
        .unwrap();

    let fresh = empty_registry();
    let mut fresh_tracked = CatalogTracked::default();
    crate::catalog::apply_catalog_snapshot(
        &fresh,
        &mut fresh_tracked,
        &payload,
        "https://93.184.216.25/c.json",
    )
    .await
    .expect("replay ok");
    assert!(
        fresh.provider("catpub").is_some(),
        "absent collection replayed"
    );
    assert!(fresh.provider("radar-foo-bar").is_some());
    assert!(
        fresh.provider("freeprov").is_none(),
        "shrunk collection stays shrunk after replay"
    );
    assert!(fresh.provider("otherprov").is_some());
}

#[tokio::test]
async fn stale_feed_after_restart_rejected_by_persisted_watermark() {
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_feed(&registry, &mut tracked, rich_feed()).await;
    let payload = tracked
        .snapshot_payload("https://93.184.216.25/c.json")
        .unwrap();
    let stored_generated_at = tracked.feed_generated_at();

    // Restart: replay, then seed with the stored watermark (the
    // CLI does exactly this), then a lagging mirror serves an
    // older feed.
    let fresh = empty_registry();
    let mut fresh_tracked = CatalogTracked::default();
    crate::catalog::apply_catalog_snapshot(
        &fresh,
        &mut fresh_tracked,
        &payload,
        "https://93.184.216.25/c.json",
    )
    .await
    .expect("replay ok");
    fresh_tracked.seed_feed_generated_at(stored_generated_at);
    let stale = serde_json::json!({
        "generated_at": 1_600_000_000,
        "providers": [],
        "daily_free_chain": []
    });
    let mock = MockUpstream::json(200, "OK", &stale.to_string()).await;
    let err = sync_remote_catalog(
        &reqwest::Client::new(),
        &fresh,
        &mock.url(),
        &mut fresh_tracked,
    )
    .await
    .expect_err("stale feed rejected after restart");
    assert!(err.contains("stale"), "{err}");
    assert!(
        fresh.provider("catpub").is_some(),
        "replayed registry not rolled back by the stale feed"
    );
}

#[tokio::test]
async fn operator_takeover_and_disabled_id_survive_replay() {
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_feed(&registry, &mut tracked, rich_feed()).await;
    let payload = tracked
        .snapshot_payload("https://93.184.216.25/c.json")
        .unwrap();

    // Restart with operator state restored from storage: groq-like
    // takeover of a catalog id (here freeprov, credentialed) and a
    // disabled catalog id (catpub).
    let fresh = empty_registry();
    fresh.set_runtime_provider(crate::ConfigProvider {
        id: "freeprov".to_string(),
        display_name: "freeprov".to_string(),
        transport: vibe_router_core::Transport {
            base_url: "https://93.184.216.35/v1/chat/completions".to_string(),
            format: WireFormat::OpenAi,
            headers: Vec::new(),
        },
        auth: Auth::bearer_single(SecretRef::Literal("operator-key".to_string())),
        models: Vec::new(),
        passthrough: false,
        billing: None,
        data_policy: None,
        allow_ollama_client_options: false,
        key_pool: std::sync::Arc::new(crate::pool::ProviderKeyPool::new(
            vec![SecretRef::Literal("operator-key".to_string())],
            vibe_router_core::KeySelectionStrategy::RoundRobin,
        )),
        discovery_claim_base: None,
    });
    fresh.set_provider_disabled("catpub", true);
    let mut fresh_tracked = CatalogTracked::default();
    crate::catalog::apply_catalog_snapshot(
        &fresh,
        &mut fresh_tracked,
        &payload,
        "https://93.184.216.25/c.json",
    )
    .await
    .expect("replay ok");
    assert_operator_provider(
        &fresh,
        "freeprov",
        "https://93.184.216.35/v1/chat/completions",
    );
    assert!(
        fresh.provider("catpub").is_none(),
        "disabled id not resurrected by replay"
    );
    assert!(!fresh_tracked.contains("catpub"));
}

#[tokio::test]
async fn file_provider_not_shadowed_by_replay() {
    let mut cfg = AppConfig::minimal();
    cfg.providers = vec![file_provider(
        "catpub",
        "https://93.184.216.35/v1/chat/completions",
        "env:CATPUB_KEY",
        vec!["operator-model"],
    )];
    let registry = Registry::from_config(&cfg);
    let mut tracked = CatalogTracked::default();
    sync_feed(&registry, &mut tracked, rich_feed()).await;
    let payload = tracked
        .snapshot_payload("https://93.184.216.25/c.json")
        .unwrap();

    let fresh = Registry::from_config(&cfg);
    let mut fresh_tracked = CatalogTracked::default();
    crate::catalog::apply_catalog_snapshot(
        &fresh,
        &mut fresh_tracked,
        &payload,
        "https://93.184.216.25/c.json",
    )
    .await
    .expect("replay ok");
    let p = fresh.provider("catpub").expect("file provider");
    assert_eq!(
        p.transport.base_url, "https://93.184.216.35/v1/chat/completions",
        "replay must not redirect a file provider"
    );
    assert!(!matches!(p.auth, Auth::None), "file credentials preserved");
    assert!(
        p.models.iter().any(|m| m.id == "m1"),
        "catalog models overlaid only"
    );
}

#[tokio::test]
async fn corrupt_snapshot_payload_errors_without_panic_or_mutation() {
    let fresh = empty_registry();
    let mut tracked = CatalogTracked::default();
    for payload in ["not json", "{}", "{\"providers\": \"nope\"}", ""] {
        let err = crate::catalog::apply_catalog_snapshot(
            &fresh,
            &mut tracked,
            payload,
            "https://93.184.216.25/c.json",
        )
        .await
        .expect_err("corrupt payload rejected");
        assert!(!err.is_empty());
    }
    assert!(fresh.provider("catpub").is_none(), "registry untouched");
    assert!(tracked.is_empty());
    assert!(
        tracked
            .snapshot_payload("https://93.184.216.25/c.json")
            .is_none(),
        "nothing applied, nothing to save"
    );
}

#[tokio::test]
async fn snapshot_payload_over_cap_is_skipped_not_truncated() {
    // Each feed body stays under the 2 MiB fetch cap, but retained
    // collections accumulate across partial feeds past the 8 MiB
    // snapshot cap: saving must skip (None), never truncate.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    let big = "x".repeat(1_800_000);
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({"providers": [
            {"id":"catpub","display_name":big.as_str(),"base_url":"https://93.184.216.10/v1/chat/completions","models":[{"id":"m1"}]}
        ]}),
    )
    .await;
    assert!(tracked
        .snapshot_payload("https://93.184.216.25/c.json")
        .is_some());
    // A stated chain member carrying the bulk (wave 168: a
    // slashless string states no member and the feed would
    // keep last-good instead of accumulating).
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({"daily_free_chain": [format!("catpub/{big}")]}),
    )
    .await;
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({"provider_models": [{"id": big.as_str()}]}),
    )
    .await;
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({"keyless_endpoints": [
            {"name":big.as_str(),"base_url":"https://93.184.216.27/v1","models":["a"]}
        ]}),
    )
    .await;
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({"providers_catalog": [
            {"provider_id":"freeprov","name":big.as_str(),"base_url":"https://93.184.216.34/v1",
             "access_section":"truly_free","requires_key":false,"wire_format":"openai_compat",
             "models":[{"id":"model-a"}]}
        ]}),
    )
    .await;
    assert_eq!(
        tracked.snapshot_payload("https://93.184.216.25/c.json"),
        None,
        "over-cap snapshot skipped whole"
    );
}

#[tokio::test]
async fn snapshot_replay_bounds_oversized_and_embedded_url_mismatch() {
    // Regression (audit): the 8 MiB cap was save-side only, and
    // replay never compared the payload's embedded url against
    // the row/config url — an oversized or mismatched row was
    // parsed and applied whole.
    let fresh = empty_registry();
    let mut tracked = CatalogTracked::default();

    // Oversized: refused before parsing, registry untouched.
    let oversized = "x".repeat(crate::catalog::MAX_SNAPSHOT_PAYLOAD_BYTES + 1);
    let err = crate::catalog::apply_catalog_snapshot(
        &fresh,
        &mut tracked,
        &oversized,
        "https://93.184.216.25/c.json",
    )
    .await
    .expect_err("oversized snapshot refused on replay");
    assert!(err.contains("cap"), "{err}");

    // Embedded url disagrees with the configured feed url:
    // ignored whole, and the credentialed urls in the error are
    // redacted (userinfo and query token alike).
    let payload = serde_json::json!({
        "url": "https://user:pass@93.184.216.24/c.json?api_key=sekrit",
        "providers": [
            {"id":"catpub","base_url":"https://93.184.216.10/v1/chat/completions",
             "models":[{"id":"m1"}]}
        ]
    })
    .to_string();
    let err = crate::catalog::apply_catalog_snapshot(
        &fresh,
        &mut tracked,
        &payload,
        "https://93.184.216.25/c.json?api_key=alsosekrit",
    )
    .await
    .expect_err("embedded-url mismatch refused");
    assert!(err.contains("does not match"), "{err}");
    assert!(!err.contains("sekrit"), "credentials redacted: {err}");
    assert!(!err.contains("pass"), "userinfo redacted: {err}");
    assert!(fresh.provider("catpub").is_none(), "nothing applied");
    assert!(tracked.is_empty());

    // Absent embedded url is a mismatch too, not a free pass.
    let payload = serde_json::json!({"providers": []}).to_string();
    let err = crate::catalog::apply_catalog_snapshot(
        &fresh,
        &mut tracked,
        &payload,
        "https://93.184.216.25/c.json",
    )
    .await
    .expect_err("absent embedded url refused");
    assert!(err.contains("<absent>"), "{err}");
}

#[test]
fn seed_feed_generated_at_clamps_far_future_stored_value() {
    // Regression (audit): a far-future stored watermark seeded
    // unclamped, so every real feed looked stale and catalog
    // sync froze until wall-clock caught up. The seed clamps
    // like the live-feed path (now + skew).
    let mut tracked = CatalogTracked::default();
    tracked.seed_feed_generated_at(Some(i64::MAX));
    let seeded = tracked.feed_generated_at().expect("seeded");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    assert!(
        seeded <= now + 300,
        "seeded {seeded} clamped to now+skew (now {now})"
    );
    assert!(seeded >= now, "clamp lands at now+skew, not in the past");
    // A sane stored value still seeds verbatim (max semantics).
    let mut tracked = CatalogTracked::default();
    tracked.seed_feed_generated_at(Some(1_700_000_000));
    assert_eq!(tracked.feed_generated_at(), Some(1_700_000_000));
}

// -- partial-feed accumulation regressions -----------------------------------

#[tokio::test]
async fn malformed_provider_model_retains_only_its_own_overlay_model() {
    // Regression: one malformed provider_models entry retained
    // EVERY previous overlay model, so a model delisted in the
    // same feed kept serving indefinitely. Only the malformed
    // entry's own model is protected from delisting.
    let registry = Registry::from_config(&snapshot_cfg());
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "provider_models": [
                {"id": "keep:free"},
                {"id": "gone:free"},
                {"id": "bad:free", "context_length": 64000}
            ]
        }),
    )
    .await;
    let ids: Vec<String> = registry
        .provider("openrouter")
        .expect("file provider")
        .models
        .iter()
        .map(|m| m.id.clone())
        .collect();
    assert!(ids.contains(&"gone:free".to_string()), "setup: {ids:?}");

    // `gone:free` is delisted; `bad:free` is present but malformed
    // (a parse error is not a delisting for that one model).
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "provider_models": [
                {"id": "keep:free"},
                {"id": "bad:free", "context_length": "not-a-number"}
            ]
        }),
    )
    .await;
    let ids: Vec<String> = registry
        .provider("openrouter")
        .expect("file provider")
        .models
        .iter()
        .map(|m| m.id.clone())
        .collect();
    assert!(ids.contains(&"keep:free".to_string()), "{ids:?}");
    assert!(
        ids.contains(&"bad:free".to_string()),
        "malformed entry's model retained: {ids:?}"
    );
    assert!(
        !ids.contains(&"gone:free".to_string()),
        "delisted model must not ride along with the malformed entry: {ids:?}"
    );
}

#[tokio::test]
async fn catalog_overlay_mention_does_not_block_legacy_cleanup() {
    // Regression: the shared protected set let a providers_catalog
    // overlay mention keep a legacy-owned registration alive after
    // `providers: []` authorized its cleanup.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"sharedprov","base_url":"https://93.184.216.36/v1/chat/completions",
                 "models":[{"id":"m1"}]}
            ]
        }),
    )
    .await;
    assert!(registry.provider("sharedprov").is_some(), "setup");

    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [],
            "providers_catalog": [
                catalog_entry("sharedprov", "card_or_deposit", true, "openai_compat")
            ]
        }),
    )
    .await;
    assert!(
        registry.provider("sharedprov").is_none(),
        "overlay mention in another collection must not block present-empty cleanup"
    );
    assert!(!tracked.contains("sharedprov"));
}

#[tokio::test]
async fn legacy_overlay_mention_does_not_block_catalog_cleanup() {
    // Mirror regression: a legacy `providers` overlay mention kept
    // a providers_catalog-owned registration alive after
    // `providers_catalog: []` authorized its cleanup.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers_catalog": [
                catalog_entry("freeprov", "truly_free", false, "openai_compat")
            ]
        }),
    )
    .await;
    assert!(registry.provider("freeprov").is_some(), "setup");

    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers_catalog": [],
            "providers": [
                {"id":"freeprov","base_url":"https://93.184.216.34/v1/chat/completions",
                 "models":[{"id":"model-a"}]}
            ]
        }),
    )
    .await;
    assert!(
        registry.provider("freeprov").is_none(),
        "overlay mention in another collection must not block present-empty cleanup"
    );
    assert!(!tracked.contains("freeprov"));
}

#[tokio::test]
async fn providers_only_shrink_rebuilds_daily_free() {
    // Regression: the daily-free rebuild condition missed
    // `providers`, so a providers-only shrink left the removed
    // provider's model in the combo as a stale member.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"catpub","base_url":"https://93.184.216.10/v1/chat/completions",
                 "models":[{"id":"m1"}]}
            ],
            "daily_free_chain": ["catpub/m1"],
            "keyless_endpoints": [
                {"name":"Free API","base_url":"https://93.184.216.28/v1","models":["free-model"]}
            ]
        }),
    )
    .await;
    let chain = registry.combo("daily-free").expect("daily-free built");
    assert!(chain.models.contains(&"catpub/m1".to_string()), "setup");
    assert!(
        chain
            .models
            .contains(&"radar-free-api/free-model".to_string()),
        "setup"
    );

    // Only `providers` present, shrunk to a different entry:
    // catpub is deregistered and its combo member must go with
    // it; the retained keyless candidate stays. (A wholly empty
    // feed would keep last-good instead.)
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"otherpub","base_url":"https://93.184.216.11/v1/chat/completions",
                 "models":[{"id":"m2"}]}
            ]
        }),
    )
    .await;
    assert!(registry.provider("catpub").is_none());
    assert_eq!(
        registry
            .combo("daily-free")
            .expect("daily-free rebuilt")
            .models,
        vec!["radar-free-api/free-model".to_string()],
        "providers-only shrink must rebuild daily-free without the stale member"
    );
}

#[tokio::test]
async fn snapshot_payload_key_order_and_malformed_round_trip() {
    // The retained snapshot is stored serialized and assembled by
    // concatenation; the payload must keep the sorted-key byte
    // shape the previous Value-map assembly produced (the CLI
    // hash check relies on it), and malformed entries must
    // round-trip verbatim through a replay.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "generated_at": 1_700_000_000,
            "updated_at": "2023-11-14T22:13:20Z",
            "providers": [
                {"id":"catpub","base_url":"https://93.184.216.10/v1/chat/completions",
                 "models":[{"id":"m1"}]}
            ],
            "daily_free_chain": ["catpub/m1"],
            "providers_catalog": [
                catalog_entry("freeprov", "truly_free", false, "openai_compat"),
                {"provider_id":"broken","models":"not-a-list"}
            ]
        }),
    )
    .await;
    let payload = tracked
        .snapshot_payload("https://93.184.216.25/c.json")
        .expect("snapshot");
    let keys = [
        "\"daily_free_chain\"",
        "\"generated_at\"",
        "\"providers\"",
        "\"providers_catalog\"",
        "\"updated_at\"",
        "\"url\"",
    ];
    let positions: Vec<usize> = keys
        .iter()
        .map(|k| {
            payload
                .find(k)
                .unwrap_or_else(|| panic!("{k} in {payload}"))
        })
        .collect();
    assert!(
        positions.windows(2).all(|w| w[0] < w[1]),
        "sorted key order: {payload}"
    );
    assert!(
        payload.contains("\"broken\""),
        "malformed retained: {payload}"
    );

    let fresh = empty_registry();
    let mut fresh_tracked = CatalogTracked::default();
    crate::catalog::apply_catalog_snapshot(
        &fresh,
        &mut fresh_tracked,
        &payload,
        "https://93.184.216.25/c.json",
    )
    .await
    .expect("replay ok");
    assert_eq!(
        fresh_tracked.snapshot_payload("https://93.184.216.25/c.json"),
        Some(payload),
        "replay re-snapshot is byte-identical, malformed entry included"
    );
}

#[tokio::test]
async fn provider_models_stating_paid_never_join_daily_free() {
    // Regression (audit): every provider_models entry joined
    // daily-free, including ones stating free=false or a
    // positive price. Two syncs: a model that turns paid must
    // also leave the combo.
    let mut cfg = AppConfig::minimal();
    cfg.providers = vec![file_provider(
        "openrouter",
        "https://openrouter.ai/api/v1/chat/completions",
        "env:OPENROUTER_API_KEY",
        vec!["base-model"],
    )];
    let registry = Registry::from_config(&cfg);
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "provider_models": [
                {"id": "vendor/good:free", "deal_type": "free"},
                {"id": "vendor/plain:free"},
                {"id": "vendor/paid", "free": false},
                {"id": "vendor/priced", "price_micros": {"prompt": 100, "completion": 200}},
                {"id": "vendor/free-but-priced", "free": true,
                 "price_micros": {"prompt": 0, "completion": 500}},
                {"id": "vendor/zero", "free": false, "price_micros": 0}
            ],
            "keyless_endpoints": []
        }),
    )
    .await;
    let models = registry.combo("daily-free").expect("combo").models;
    assert!(
        models.contains(&"openrouter/vendor/good:free".to_string()),
        "{models:?}"
    );
    assert!(
        models.contains(&"openrouter/vendor/plain:free".to_string()),
        "{models:?}"
    );
    for paid in [
        "openrouter/vendor/paid",
        "openrouter/vendor/priced",
        "openrouter/vendor/free-but-priced",
        "openrouter/vendor/zero",
    ] {
        assert!(
            !models.contains(&paid.to_string()),
            "{paid} must not join: {models:?}"
        );
    }

    // Second sync: the previously free models now state paid
    // terms; they must leave, and only the newly free one joins.
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "provider_models": [
                {"id": "vendor/good:free", "free": false},
                {"id": "vendor/plain:free",
                 "price_micros": {"prompt": 10, "completion": 10}},
                {"id": "vendor/new:free", "free": true, "price_micros": 0}
            ],
            "keyless_endpoints": []
        }),
    )
    .await;
    assert_eq!(
        registry.combo("daily-free").expect("combo").models,
        vec!["openrouter/vendor/new:free".to_string()]
    );
}

#[tokio::test]
async fn daily_free_members_are_concrete_never_combo_alias_or_self() {
    // Regression (audit): chain entries naming a combo, an alias,
    // an auto-combo, or daily-free/free themselves resolved Ok
    // and were written as members. Only concrete provider/model
    // ids may be written, on the first sync (when daily-free/free
    // do not exist yet) and on later syncs (when they do).
    let registry = empty_registry();
    registry.set_runtime_combo(Combo::new("my-combo", vec!["catpub/m1".into()]));
    registry.set_alias("my-alias", "catpub/m1");
    let mut tracked = CatalogTracked::default();
    let feed = serde_json::json!({
        "providers": [
            {"id": "catpub", "base_url": "https://93.184.216.34/v1/chat/completions",
             "models": [{"id": "m1"}, {"id": "deepseek-chat"}]},
            {"id": "otherpub", "base_url": "https://93.184.216.34/v1/chat/completions",
             "models": [{"id": "deepseek-chat"}]}
        ],
        "daily_free_chain": [
            "daily-free", "free", "my-combo", "my-alias",
            "deepseek-chat", "catpub/m1"
        ]
    });
    for _ in 0..2 {
        sync_feed(&registry, &mut tracked, feed.clone()).await;
        let models = registry.combo("daily-free").expect("combo").models;
        assert_eq!(
            models,
            vec!["catpub/m1".to_string()],
            "only the concrete member may be written"
        );
    }
}

#[tokio::test]
async fn empty_model_legacy_and_keyless_providers_never_become_passthroughs() {
    // Regression (audit): legacy/keyless entries with no models
    // (or only empty/whitespace ids) registered as model-less
    // passthroughs. Empty ids are dropped in every shape, and a
    // previously registered provider whose models vanish is
    // deregistered on the next sync.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    let mut catalog_blank = catalog_entry("blankcat", "truly_free", false, "openai_compat");
    catalog_blank["models"] = serde_json::json!([{"id": ""}, {"id": "   "}]);
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id": "emptyprov", "base_url": "https://93.184.216.34/v1/chat/completions",
                 "models": []},
                {"id": "blankprov", "base_url": "https://93.184.216.34/v1/chat/completions",
                 "models": [{"id": ""}, {"id": "  "}]},
                {"id": "realprov", "base_url": "https://93.184.216.34/v1/chat/completions",
                 "models": [{"id": ""}, {"id": "m1"}]}
            ],
            "keyless_endpoints": [
                {"name": "Empty Keyless", "base_url": "https://93.184.216.34/v1", "models": []},
                {"name": "Blank Keyless", "base_url": "https://93.184.216.34/v1",
                 "models": ["", "  ", {"id": " "}]},
                {"name": "Real Keyless", "base_url": "https://93.184.216.34/v1",
                 "models": ["", "km"]}
            ],
            "providers_catalog": [catalog_blank],
            "daily_free_chain": ["realprov/m1"]
        }),
    )
    .await;
    for absent in [
        "emptyprov",
        "blankprov",
        "blankcat",
        "radar-empty-keyless",
        "radar-blank-keyless",
    ] {
        assert!(
            registry.provider(absent).is_none(),
            "{absent} must not register"
        );
    }
    let real = registry.provider("realprov").expect("real provider");
    assert_eq!(
        real.models
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>(),
        vec!["m1"],
        "empty ids dropped, real model kept"
    );
    let keyless = registry.provider("radar-real-keyless").expect("keyless");
    assert_eq!(
        keyless
            .models
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>(),
        vec!["km"]
    );
    let models = registry.combo("daily-free").expect("combo").models;
    assert!(models.contains(&"realprov/m1".to_string()), "{models:?}");
    assert!(
        models.contains(&"radar-real-keyless/km".to_string()),
        "{models:?}"
    );
    assert!(
        models.iter().all(|m| !m.ends_with('/')),
        "no empty-model member: {models:?}"
    );

    // Second sync: the real providers' models vanish beside
    // usable siblings — the catalog-owned registrations are
    // deregistered, not left as passthroughs. (Wave 173
    // batch B: a collection reduced to only model-less
    // entries states nothing and keeps last-good instead;
    // pinned by model_less_collection_keeps_last_good_
    // wave173. The usable siblings make this a real
    // shrink, and the explicitly empty catalog/chain
    // collections still delist.)
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id": "realprov", "base_url": "https://93.184.216.34/v1/chat/completions",
                 "models": []},
                {"id": "otherprov", "base_url": "https://93.184.216.34/v1/chat/completions",
                 "models": [{"id": "m2"}]}
            ],
            "keyless_endpoints": [
                {"name": "Real Keyless", "base_url": "https://93.184.216.34/v1", "models": []},
                {"name": "Other Keyless", "base_url": "https://93.184.216.34/v1",
                 "models": ["km2"]}
            ],
            "providers_catalog": [],
            "daily_free_chain": []
        }),
    )
    .await;
    assert!(registry.provider("realprov").is_none(), "deregistered");
    assert!(
        registry.provider("radar-real-keyless").is_none(),
        "deregistered"
    );
    assert!(registry.provider("otherprov").is_some());
    assert!(registry.provider("radar-other-keyless").is_some());
    let models = registry.combo("daily-free").expect("combo").models;
    assert!(
        models
            .iter()
            .all(|m| !m.starts_with("realprov/") && !m.starts_with("radar-real-keyless/")),
        "vanished members leave daily-free: {models:?}"
    );
}

#[tokio::test]
async fn catalog_fetch_error_redacts_credentialed_feed_url() {
    // Regression (audit): reqwest errors embed the full feed URL,
    // leaking userinfo and query credentials into the log.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let err = sync_remote_catalog(
        &client,
        &registry,
        "http://feeduser:sekritpass@127.0.0.1:9/catalog.json?api_key=sekritkey",
        &mut tracked,
    )
    .await
    .expect_err("closed port must fail");
    assert!(!err.contains("sekritpass"), "password leaked: {err}");
    assert!(!err.contains("sekritkey"), "query credential leaked: {err}");
    assert!(!err.contains("feeduser"), "userinfo leaked: {err}");
    assert!(
        err.contains("***@127.0.0.1:9/catalog.json"),
        "redacted form named: {err}"
    );
}

#[tokio::test]
async fn providers_catalog_unchanged_url_refresh_skips_ssrf_recheck() {
    // Steady state: an owned registration whose stored base_url
    // equals the feed's normalized URL was vetted at registration
    // and the transport re-checks per request, so the refresh must
    // not re-resolve/re-check DNS every sync (legacy already skips
    // unchanged URLs). Simulate "the check would now fail" by
    // pointing the owned registration at a blocked literal and
    // stating that same URL in the feed: pre-fix the refresh was
    // rejected and the model list stayed stale; the refresh must
    // apply. A *changed* URL is still checked.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers_catalog": [catalog_entry("steady", "truly_free", false, "openai_compat")]
        }),
    )
    .await;
    assert!(registry.provider("steady").is_some());

    let blocked = "http://127.0.0.1:20129/v1/chat/completions";
    let mut p = (*registry.provider("steady").unwrap()).clone();
    p.transport.base_url = blocked.to_string();
    registry.set_runtime_provider(p);

    // Same URL (feed form normalizes to the stored form), new model.
    let mut entry = catalog_entry("steady", "truly_free", false, "openai_compat");
    entry["base_url"] = serde_json::json!("http://127.0.0.1:20129/v1");
    entry["models"] = serde_json::json!([{"id": "model-b"}]);
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({ "providers_catalog": [entry] }),
    )
    .await;
    let p = registry
        .provider("steady")
        .expect("unchanged-URL registration kept");
    assert_eq!(p.transport.base_url, blocked);
    assert_eq!(
        p.models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        vec!["model-b"],
        "unchanged URL refresh must apply without an SSRF re-check"
    );

    // Changed URL to another blocked host: still checked, previous
    // registration kept whole.
    let mut entry = catalog_entry("steady", "truly_free", false, "openai_compat");
    entry["base_url"] = serde_json::json!("http://127.0.0.2:20129/v1");
    entry["models"] = serde_json::json!([{"id": "model-c"}]);
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({ "providers_catalog": [entry] }),
    )
    .await;
    let p = registry.provider("steady").expect("previous kept");
    assert_eq!(
        p.transport.base_url, blocked,
        "changed blocked URL rejected"
    );
    assert_eq!(p.models[0].id, "model-b", "rejected refresh keeps models");
}

#[tokio::test]
async fn keyless_unchanged_url_refresh_skips_ssrf_recheck() {
    // Same steady-state skip for keyless endpoints (see
    // providers_catalog_unchanged_url_refresh_skips_ssrf_recheck).
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "keyless_endpoints": [
                {"name": "Steady End", "base_url": "https://93.184.216.34/v1",
                 "models": ["m1"]}
            ]
        }),
    )
    .await;
    assert!(registry.provider("radar-steady-end").is_some());

    let blocked = "http://127.0.0.1:20129/v1/chat/completions";
    let mut p = (*registry.provider("radar-steady-end").unwrap()).clone();
    p.transport.base_url = blocked.to_string();
    registry.set_runtime_provider(p);

    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "keyless_endpoints": [
                {"name": "Steady End", "base_url": "http://127.0.0.1:20129/v1",
                 "models": ["m2"]}
            ]
        }),
    )
    .await;
    let p = registry
        .provider("radar-steady-end")
        .expect("unchanged-URL registration kept");
    assert_eq!(p.transport.base_url, blocked);
    assert_eq!(
        p.models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        vec!["m2"],
        "unchanged URL refresh must apply without an SSRF re-check"
    );

    // Changed URL to another blocked host: still checked.
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "keyless_endpoints": [
                {"name": "Steady End", "base_url": "http://127.0.0.2:20129/v1",
                 "models": ["m3"]}
            ]
        }),
    )
    .await;
    let p = registry
        .provider("radar-steady-end")
        .expect("previous kept");
    assert_eq!(
        p.transport.base_url, blocked,
        "changed blocked URL rejected"
    );
    assert_eq!(p.models[0].id, "m2", "rejected refresh keeps models");
}

#[tokio::test]
async fn rotating_truncated_feed_retention_is_capped() {
    // Truncation retention must be bounded: each truncated sync
    // retains the previous head's registrations and adds a fresh
    // head, so a rotating feed grew the retained runtime set (and
    // the registry) without bound for the life of the process.
    // Retention is capped at twice the per-feed provider cap with
    // least-recently-seen eviction; evicted anonymous registrations
    // are deregistered. A later non-truncated sync still cleans up
    // fully.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    let ip = "https://93.184.216.34/v1/chat/completions";
    for prefix in ["a", "b", "c"] {
        let mut providers: Vec<serde_json::Value> = (0..2000)
            .map(|i| {
                serde_json::json!({"id": format!("{prefix}{i}"), "base_url": ip,
                    "models": [{"id": "m0"}]})
            })
            .collect();
        // One entry past the cap makes the collection truncated,
        // so the previous head is retained instead of delisted.
        providers.push(
            serde_json::json!({"id": format!("tail{prefix}"), "base_url": ip,
            "models": [{"id": "m0"}]}),
        );
        sync_feed(
            &registry,
            &mut tracked,
            serde_json::json!({ "providers": providers }),
        )
        .await;
    }
    assert!(
        tracked.len() <= 4000,
        "retained runtime set capped at 2x feed cap, got {}",
        tracked.len()
    );
    assert!(
        registry.provider("a0").is_none(),
        "least-recently-seen retained registration evicted + deregistered"
    );
    assert!(
        registry.provider("b0").is_some(),
        "more recently seen retained registration survives"
    );
    assert!(registry.provider("c0").is_some(), "fresh head registered");

    // Non-truncated sync: full cleanup of everything not listed.
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [{"id": "c0", "base_url": ip, "models": [{"id": "m0"}]}]
        }),
    )
    .await;
    assert_eq!(tracked.len(), 1, "non-truncated sync cleans up fully");
    assert!(registry.provider("b0").is_none());
    assert!(registry.provider("c1").is_none());
    assert!(registry.provider("c0").is_some());
}

#[tokio::test]
async fn stated_capabilities_ingest_tolerantly_and_gate_resolution() {
    // Legacy shape: recognized names + aliases state capability,
    // unknown names drop, a malformed (non-array) value states
    // nothing — and none of it skips the entry.
    let feed = serde_json::json!({
        "providers": [
            {"id":"sidecat","base_url":"https://93.184.216.30/v1/chat/completions",
             "models":[
                {"id":"emb","capabilities":["embeddings","tts","bogus-cap"]},
                {"id":"plain","capabilities":"embeddings"},
                {"id":"named-embedding-model"}
             ]}
        ],
        "daily_free_chain": []
    })
    .to_string();
    let mock = MockUpstream::json(200, "OK", &feed).await;
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_remote_catalog(
        &reqwest::Client::new(),
        &registry,
        &mock.url(),
        &mut tracked,
    )
    .await
    .expect("sync ok");
    let p = registry.provider("sidecat").expect("registered");
    let emb = p.models.iter().find(|m| m.id == "emb").unwrap();
    assert!(emb
        .capabilities
        .contains(&vibe_router_core::Capability::Embeddings));
    assert!(emb
        .capabilities
        .contains(&vibe_router_core::Capability::AudioSpeech));
    assert_eq!(emb.capabilities.len(), 2, "unknown name dropped");
    for id in ["plain", "named-embedding-model"] {
        let model = p.models.iter().find(|m| m.id == id).unwrap();
        assert!(
            model.capabilities.is_empty(),
            "{id}: malformed/absent capabilities state nothing, id text states nothing"
        );
    }
    // Resolution carries the stated set onto the candidate the
    // side-endpoint gate reads.
    let resolution = registry.resolve("sidecat/emb").expect("resolves");
    let candidates = resolution.into_candidates();
    assert!(candidates[0]
        .capabilities
        .contains(&vibe_router_core::Capability::Embeddings));
    // Snapshot replay preserves the stated set (serde round-trip
    // of the retained feed).
    let payload = tracked
        .snapshot_payload("https://93.184.216.30/catalog.json")
        .expect("snapshot");
    let registry2 = empty_registry();
    let mut tracked2 = CatalogTracked::default();
    crate::catalog::apply_catalog_snapshot(
        &registry2,
        &mut tracked2,
        &payload,
        "https://93.184.216.30/catalog.json",
    )
    .await
    .expect("replay ok");
    let p2 = registry2.provider("sidecat").expect("replayed");
    assert!(p2.models[0]
        .capabilities
        .contains(&vibe_router_core::Capability::Embeddings));
}

#[tokio::test]
async fn one_time_credit_apmix_grant_survives_ingest_replay_and_daily_free_guard() {
    // Wave 94 batch E regression: APMix shape. Operator
    // even declares free:true; grant must win, daily-free
    // legacy chain must exclude it, direct routing stays.
    let mut cfg = AppConfig::minimal();
    let mut apmix = file_provider(
        "apmix",
        "https://93.184.216.40/v1/chat/completions",
        "env:APMIX_API_KEY",
        vec!["hy4-flash-free"],
    );
    apmix.models[0].free = Some(true);
    apmix.models[0].price_micros = Some(vibe_router_core::PriceMicros {
        prompt: 0,
        completion: 0,
    });
    cfg.providers = vec![apmix];
    let registry = Registry::from_config(&cfg);
    let mut tracked = CatalogTracked::default();
    let note = "5,000,000 weighted tokens; roughly 50M model tokens at 0.1x";
    sync_feed(&registry, &mut tracked, serde_json::json!({
        "providers": [
            {"id":"catpub","base_url":"https://93.184.216.10/v1/chat/completions",
             "models":[{"id":"m1"}]}
        ],
        "daily_free_chain": ["apmix/hy4-flash-free", "catpub/m1"],
        "providers_catalog": [{
            "provider_id":"apmix","name":"APMix",
            "base_url":"https://93.184.216.40/v1",
            "access_section":"credits_only","requires_key":true,
            "claim_url":"https://apmix.example/claim",
            "wire_format":"openai_compat",
            "models":[{
                "id":"hy4-flash-free","free":true,
                "billing":{"offer_type":"free_credits","requires_card":true,"requires_deposit":false},
                "limits":{"grant_tokens_total":5_000_000,"limit_note":note}
            }]
        }]
    })).await;

    let check = |registry: &Registry| {
        let p = registry.provider("apmix").expect("registered");
        let spec = p
            .models
            .iter()
            .find(|m| m.id == "hy4-flash-free")
            .expect("model");
        let offer = spec.stated_offer.as_ref().expect("offer stated");
        assert_eq!(offer.kind, vibe_router_core::StatedOfferKind::OneTimeCredit);
        assert_eq!(offer.grant_tokens_total, Some(5_000_000));
        assert_eq!(offer.note.as_deref(), Some(note));
        assert_eq!(offer.requires_card, Some(true));
        assert_eq!(
            offer.claim_url.as_deref(),
            Some("https://apmix.example/claim")
        );
        let limits = spec.stated_limits.as_ref().expect("limits");
        assert_eq!(limits.grant_tokens_total, Some(5_000_000));
        assert_eq!(limits.note.as_deref(), Some(note));
        assert!(!limits.has_quota(), "grant is not recurring quota");
        assert_eq!(spec.effective_free(), Some(false));
        assert_eq!(spec.effective_price_micros(), None);
        let info = registry
            .list()
            .into_iter()
            .find(|m| m.id == "apmix/hy4-flash-free")
            .expect("listed");
        assert_eq!(info.free, Some(false));
        assert_eq!(info.price_micros, None);
        assert_eq!(
            info.stated_offer.as_ref().unwrap().grant_tokens_total,
            Some(5_000_000)
        );
        let cands = registry
            .resolve("apmix/hy4-flash-free")
            .expect("direct routes")
            .into_candidates();
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].free, Some(false));
        assert!(cands[0].is_one_time_credit());
        let daily = registry.combo("daily-free").expect("daily-free combo");
        assert_eq!(
            daily.models,
            vec!["catpub/m1".to_string()],
            "credits-only excluded from daily-free despite legacy chain + operator free"
        );
    };
    check(&registry);

    let payload = tracked
        .snapshot_payload("https://93.184.216.25/catalog.json")
        .expect("snapshot");
    let fresh = Registry::from_config(&cfg);
    let mut fresh_tracked = CatalogTracked::default();
    crate::catalog::apply_catalog_snapshot(
        &fresh,
        &mut fresh_tracked,
        &payload,
        "https://93.184.216.25/catalog.json",
    )
    .await
    .expect("replay");
    check(&fresh);
}

#[tokio::test]
async fn one_time_credit_unregistered_catalog_offers_and_atria_grant_wins() {
    // Unregistered APMix/cline/byteplus told via catalog_offers;
    // grant null stays null. Atria truly_free+grant auto-registers
    // but labelled one-time and excluded from daily-free.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_feed(&registry, &mut tracked, serde_json::json!({
        "daily_free_chain": ["atria/model-a"],
        "providers_catalog": [
            {"provider_id":"apmix","name":"APMix","base_url":"https://93.184.216.40/v1",
             "access_section":"credits_only","requires_key":true,
             "claim_url":"https://apmix.example/claim","wire_format":"openai_compat",
             "models":[{"id":"hy4-flash-free","billing":{"offer_type":"free_credits","requires_card":false},
                        "limits":{"grant_tokens_total":5_000_000,"limit_note":"weighted"}}]},
            {"provider_id":"cline","name":"Cline","base_url":"https://93.184.216.41/v1",
             "access_section":"credits_only","requires_key":true,
             "claim_url":"https://cline.example/claim","wire_format":"openai_compat",
             "models":[{"id":"m","billing":{"offer_type":"free_credits"},
                        "limits":{"grant_tokens_total":null,"limit_note":"credits"}}]},
            {"provider_id":"byteplus","name":"BytePlus","base_url":"https://93.184.216.42/v1",
             "access_section":"credits_only","requires_key":true,
             "claim_url":"https://byteplus.example/claim","wire_format":"openai_compat",
             "models":[
                {"id":"a","billing":{"offer_type":"free_credits"},"limits":{"grant_tokens_total":500_000}},
                {"id":"b","billing":{"offer_type":"free_credits"},"limits":{"grant_tokens_total":500_000}}
             ]},
            {"provider_id":"atria","name":"Atria","base_url":"https://93.184.216.43/v1",
             "access_section":"truly_free","requires_key":false,
             "claim_url":"https://atria.example/claim","wire_format":"openai_compat",
             "models":[{"id":"model-a","free":true,
                        "billing":{"offer_type":"truly_free"},
                        "limits":{"grant_tokens_total":100_000_000,"limit_note":"one-time grant"}}]}
        ]
    })).await;

    let offers = registry.catalog_offers();
    let by_id = |id: &str| {
        offers
            .iter()
            .find(|o| o.provider_id == id)
            .unwrap_or_else(|| panic!("{id} in catalog_offers: {offers:?}"))
    };
    assert_eq!(by_id("apmix").grant_tokens_total(), Some(5_000_000));
    assert_eq!(by_id("apmix").note(), Some("weighted"));
    assert_eq!(
        by_id("apmix").claim_url.as_deref(),
        Some("https://apmix.example/claim")
    );
    assert_eq!(
        by_id("cline").grant_tokens_total(),
        None,
        "size not stated, never invented"
    );
    assert_eq!(by_id("byteplus").grant_tokens_total(), Some(500_000));
    assert!(
        registry.provider("apmix").is_none(),
        "unregistered has no route"
    );

    let p = registry.provider("atria").expect("atria auto-registered");
    let spec = &p.models[0];
    assert!(spec.is_one_time_credit(), "grant wins over truly_free");
    assert_eq!(spec.effective_free(), Some(false));
    let info = registry
        .list()
        .into_iter()
        .find(|m| m.id == "atria/model-a")
        .expect("listed");
    assert_eq!(info.free, Some(false));
    assert_eq!(
        info.stated_offer.unwrap().grant_tokens_total,
        Some(100_000_000)
    );
    // Daily-free must not contain atria; combo may be absent/empty.
    if let Some(daily) = registry.combo("daily-free") {
        assert!(
            !daily.models.iter().any(|m| m == "atria/model-a"),
            "atria excluded daily-free: {:?}",
            daily.models
        );
    }
    let cands = registry
        .resolve("atria/model-a")
        .expect("normal routing")
        .into_candidates();
    assert_eq!(cands[0].free, Some(false));
    assert!(cands[0].is_one_time_credit());
}

#[tokio::test]
async fn unknown_offer_vocabulary_never_daily_free_wave95() {
    // Wave 95 batch C: `trial_credits` beside free:true
    // used to derive a recurring free tier and join
    // daily-free. Unknown vocabulary is fail-closed: the
    // route still serves directly, but it is not
    // known-free and never joins daily-free, legacy chain
    // naming it included. Spaced `signup credits` is
    // one-time credit with no invented grant size.
    let mut cfg = AppConfig::minimal();
    let mut trial = file_provider(
        "trial",
        "https://93.184.216.50/v1/chat/completions",
        "env:TRIAL_API_KEY",
        vec!["m"],
    );
    trial.models[0].free = Some(true);
    cfg.providers = vec![trial];
    let registry = Registry::from_config(&cfg);
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"catpub","base_url":"https://93.184.216.10/v1/chat/completions",
                 "models":[{"id":"m1"}]}
            ],
            "daily_free_chain": ["trial/m", "catpub/m1"],
            "providers_catalog": [{
                "provider_id":"trial","name":"Trial",
                "base_url":"https://93.184.216.50/v1",
                "access_section":"truly_free","requires_key":true,
                "wire_format":"openai_compat",
                "models":[{
                    "id":"m","free":true,
                    "billing":{"offer_type":"trial_credits"}
                }]
            },{
                "provider_id":"signup","name":"Signup",
                "base_url":"https://93.184.216.51/v1",
                "access_section":"credits only","requires_key":true,
                "wire_format":"openai_compat",
                "models":[{
                    "id":"m","free":true,
                    "billing":{"offer_type":"signup credits"}
                }]
            }]
        }),
    )
    .await;
    let spec = &registry.provider("trial").expect("registered").models[0];
    assert_eq!(spec.stated_offer.as_ref().unwrap().kind.as_str(), "unknown");
    assert_eq!(spec.effective_free(), None);
    let info = registry
        .list()
        .into_iter()
        .find(|m| m.id == "trial/m")
        .expect("listed");
    assert_eq!(info.free, None);
    let cands = registry
        .resolve("trial/m")
        .expect("direct routes")
        .into_candidates();
    assert_eq!(cands[0].free, None);
    let daily = registry.combo("daily-free").expect("daily-free combo");
    assert_eq!(
        daily.models,
        vec!["catpub/m1".to_string()],
        "unknown offer excluded from daily-free"
    );
    // The signup-credits provider is unregistered
    // credits-only: catalog_offers labels it one-time,
    // grant size not stated.
    let offers = registry.catalog_offers();
    let signup = offers
        .iter()
        .find(|o| o.provider_id == "signup")
        .expect("signup in catalog_offers");
    assert_eq!(signup.grant_tokens_total(), None);
}

#[tokio::test]
async fn strict_json_dialect_feed_keeps_last_good_wave170() {
    // Pin (wave 170 batch B): the deploy mirror/watchdog shape
    // checks judged Python's wider json dialect, so a publish
    // carrying a stated entry plus NaN/Infinity, a lone
    // surrogate escape, 1e999, a 400-digit integer, 200-deep
    // nesting, a UTF-16/32 encoding, or a UTF-8 BOM passed
    // there and displaced their last-good copy, yet this sync
    // rejected every one at parse. The scripts now judge the
    // same strict dialect; this pin keeps the Router side of
    // that contract: each shape errors and the last-good
    // registration stands.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"catpub","base_url":"https://93.184.216.10/v1/chat/completions",
                 "models":[{"id":"m1"}]}
            ]
        }),
    )
    .await;
    assert!(
        registry.provider("catpub").is_some(),
        "last-good registered"
    );

    let good = r#"{"providers":[{"id":"catpub"}]}"#;
    let mut bodies: Vec<(&str, Vec<u8>)> = vec![
        (
            "nan",
            br#"{"providers":[{"id":"catpub"}],"x":NaN}"#.to_vec(),
        ),
        (
            "infinity",
            br#"{"providers":[{"id":"catpub"}],"x":Infinity}"#.to_vec(),
        ),
        (
            "neg_infinity",
            br#"{"providers":[{"id":"catpub"}],"x":-Infinity}"#.to_vec(),
        ),
        (
            "lone_surrogate",
            br#"{"providers":[{"id":"catpub\ud800"}]}"#.to_vec(),
        ),
        (
            "float_overflow",
            br#"{"providers":[{"id":"catpub"}],"x":1e999}"#.to_vec(),
        ),
        (
            "bigint_overflow",
            format!(
                "{{\"providers\":[{{\"id\":\"catpub\"}}],\"x\":{}}}",
                "9".repeat(400)
            )
            .into_bytes(),
        ),
        (
            "deep200",
            format!(
                "{{\"providers\":[{{\"id\":\"catpub\"}}],\"x\":{}{}}}",
                "[".repeat(200),
                "]".repeat(200)
            )
            .into_bytes(),
        ),
        (
            "utf16",
            good.encode_utf16()
                .flat_map(|unit| unit.to_le_bytes())
                .collect(),
        ),
        (
            "bom",
            [b"\xef\xbb\xbf".as_slice(), good.as_bytes()].concat(),
        ),
    ];
    for (name, body) in bodies.drain(..) {
        let mock = MockUpstream::bytes(200, "application/json", body).await;
        let err = sync_remote_catalog(
            &reqwest::Client::new(),
            &registry,
            &mock.url(),
            &mut tracked,
        )
        .await
        .expect_err("strict-dialect shape must error");
        assert!(
            err.contains("catalog parse failed"),
            "{name}: parse error, got {err}"
        );
        assert!(
            registry.provider("catpub").is_some(),
            "{name}: last-good registration stands"
        );
    }
}

#[tokio::test]
async fn stale_stated_feed_keeps_last_good_wave171() {
    // Pin (wave 171 batch B): the deploy mirror/watchdog shape
    // checks judged shape and dialect only, so a stated
    // publish generated before their standing last-good (a
    // rolled-back or lagging-mirror snapshot) passed there,
    // served/installed, and displaced the last-good bytes,
    // yet this sync rejected it as stale under the monotonic
    // guard. The scripts now judge the same watermark; this
    // pin keeps the Router side of that contract: a stale
    // stated feed errors, the last-good registration stands,
    // and the stale entry never registers. A within-skew
    // older feed and a timestamp-less legacy feed still
    // apply, exactly as the scripts judge them.
    let registry = empty_registry();
    let mut tracked = CatalogTracked::default();
    let fresh_ts = 1_700_000_000;
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "generated_at": fresh_ts,
            "providers": [
                {"id":"catpub","base_url":"https://93.184.216.10/v1/chat/completions",
                 "models":[{"id":"m1"}]}
            ],
            "daily_free_chain": ["catpub/m1"]
        }),
    )
    .await;
    assert!(
        registry.provider("catpub").is_some(),
        "last-good registered"
    );

    // Stated, shape-ok, one hour older: stale, not a shrink.
    let stale = serde_json::json!({
        "generated_at": fresh_ts - 3600,
        "providers": [
            {"id":"stalepub","base_url":"https://93.184.216.11/v1/chat/completions",
             "models":[{"id":"m1"}]}
        ],
        "daily_free_chain": ["stalepub/m1"]
    })
    .to_string();
    let mock = MockUpstream::json(200, "OK", &stale).await;
    let err = sync_remote_catalog(
        &reqwest::Client::new(),
        &registry,
        &mock.url(),
        &mut tracked,
    )
    .await
    .expect_err("stale stated feed must error");
    assert!(err.contains("stale"), "stale error, got {err}");
    assert!(
        registry.provider("catpub").is_some(),
        "last-good registration stands"
    );
    assert!(
        registry.provider("stalepub").is_none(),
        "stale entry never registers"
    );

    // The updated_at spelling of the same stale publish.
    let stale_updated = serde_json::json!({
        "updated_at": "2023-11-14T21:13:20Z",
        "providers": [
            {"id":"stalepub","base_url":"https://93.184.216.11/v1/chat/completions",
             "models":[{"id":"m1"}]}
        ]
    })
    .to_string();
    let mock = MockUpstream::json(200, "OK", &stale_updated).await;
    let err = sync_remote_catalog(
        &reqwest::Client::new(),
        &registry,
        &mock.url(),
        &mut tracked,
    )
    .await
    .expect_err("stale updated_at feed must error");
    assert!(err.contains("stale"), "stale error, got {err}");
    assert!(registry.provider("catpub").is_some());

    // Within the 300s skew tolerance: applies.
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "generated_at": fresh_ts - 120,
            "providers": [
                {"id":"catpub","base_url":"https://93.184.216.10/v1/chat/completions",
                 "models":[{"id":"m1"}]}
            ],
            "daily_free_chain": ["catpub/m1"]
        }),
    )
    .await;
    assert!(registry.provider("catpub").is_some());

    // No timestamp at all: legacy feed applies and does not
    // move the watermark, so the stale publish still errors.
    sync_feed(
        &registry,
        &mut tracked,
        serde_json::json!({
            "providers": [
                {"id":"catpub","base_url":"https://93.184.216.10/v1/chat/completions",
                 "models":[{"id":"m1"}]}
            ],
            "daily_free_chain": ["catpub/m1"]
        }),
    )
    .await;
    let mock = MockUpstream::json(200, "OK", &stale).await;
    let err = sync_remote_catalog(
        &reqwest::Client::new(),
        &registry,
        &mock.url(),
        &mut tracked,
    )
    .await
    .expect_err("watermark unmoved by legacy feed");
    assert!(err.contains("stale"), "stale error, got {err}");
    assert!(registry.provider("catpub").is_some());
}
