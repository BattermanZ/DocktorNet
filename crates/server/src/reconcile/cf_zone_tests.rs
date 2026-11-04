//! Cloudflare DNS across several managed zones, driven through the
//! reconciler against a mockito Cloudflare API serving two zones: `z`, the
//! default zone, named example.com, and `z2`, named example.org.

use super::*;
use crate::audit::CfUnmanagedZone;
use crate::{db, storage};
use docktornet_core::{ContainerEntry, MachineId};
use mockito::{Matcher, Mock, ServerGuard};
use serde_json::json;
use std::collections::BTreeMap;
use tempfile::{TempDir, tempdir};

struct Fixture {
    dir: TempDir,
    pool: Db,
    cf: ServerGuard,
    reconciler: Reconciler,
}

/// A reconciler managing `z` (the default zone) and `extra` zones, against a
/// Cloudflare mock that names `z` and `z2`.
async fn fixture(extra: &[&str]) -> Fixture {
    let dir = tempdir().unwrap();
    let pool = db::connect(&dir.path().join("t.db")).await.unwrap();
    let mut cf = mockito::Server::new_async().await;
    for (id, name) in [("z", "example.com"), ("z2", "example.org")] {
        cf.mock("GET", format!("/zones/{id}").as_str())
            .with_status(200)
            .with_body(json!({"success": true, "result": {"id": id, "name": name}}).to_string())
            .create_async()
            .await;
    }
    let reconciler = reconciler_for(&pool, &dir, &cf, extra);
    Fixture {
        dir,
        pool,
        cf,
        reconciler,
    }
}

/// A reconciler over `pool` managing `z` (the default zone) and `extra`
/// zones, against the Cloudflare mock `cf`. A second one over the same pool
/// stands for the server restarted with another zone configuration.
fn reconciler_for(pool: &Db, dir: &TempDir, cf: &ServerGuard, extra: &[&str]) -> Reconciler {
    let npm = crate::integrations::npm::NpmClient::new(crate::config::NpmConfig {
        url: url::Url::parse(&cf.url()).unwrap(),
        user: "u".into(),
        password: "p".into(),
    });
    let client = crate::integrations::cloudflare::CloudflareClient::with_base_url(
        crate::config::CloudflareConfig {
            api_token: "t".into(),
            zone_id: "z".into(),
            extra_zone_ids: extra.iter().map(|id| id.to_string()).collect(),
        },
        cf.url(),
    );
    Reconciler::with_clients(
        pool.clone(),
        ReconcileOptions {
            dry_run: false,
            adopt_existing: false,
            gatus_config_dir: dir.path().join("gatus"),
        },
        npm,
        client,
    )
}

/// `cf.dns` labels for `name`, with a zone label when `zone` is given, plus a
/// Gatus monitor so the container stays a service whatever its DNS labels.
fn labels(name: &str, zone: Option<&str>) -> BTreeMap<String, String> {
    let mut labels: BTreeMap<String, String> = [
        ("docktornet.cf.dns.name", name),
        ("docktornet.cf.dns.target", "home.example.com"),
        ("docktornet.cf.dns.proxied", "false"),
        ("docktornet.gatus.0.url", "http://app:80"),
        ("docktornet.gatus.0.interval", "60s"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    if let Some(zone) = zone {
        labels.insert("docktornet.cf.dns.zone".into(), zone.into());
    }
    labels
}

fn entry(name: &str, zone: Option<&str>) -> ContainerEntry {
    ContainerEntry {
        name: name.into(),
        labels: labels(name, zone),
    }
}

async fn push(reconciler: &Reconciler, at: u64, containers: Vec<ContainerEntry>) {
    reconciler.set_now(at as i64);
    reconciler
        .reconcile_snapshot(&Snapshot {
            machine_id: MachineId::new("m1").unwrap(),
            forward_host: "10.0.0.1".into(),
            taken_at: at,
            containers,
            agent_version: None,
        })
        .await
        .unwrap();
}

/// Store `containers` as machine `m1`'s last snapshot, as an earlier push
/// would have, without reconciling anything.
async fn seed(pool: &Db, containers: Vec<ContainerEntry>) {
    storage::upsert_snapshot(
        pool,
        &Snapshot {
            machine_id: MachineId::new("m1").unwrap(),
            forward_host: "10.0.0.1".into(),
            taken_at: 1,
            containers,
            agent_version: None,
        },
        1,
    )
    .await
    .unwrap();
}

/// The marker lookup for `service` in `zone`, finding nothing.
async fn no_marked_record(cf: &mut ServerGuard, zone: &str, service: &str) -> Mock {
    cf.mock("GET", format!("/zones/{zone}/dns_records").as_str())
        .match_query(Matcher::UrlEncoded(
            "comment.exact".into(),
            format!("docktornet:{service}"),
        ))
        .with_status(200)
        .with_body(r#"{"success":true,"result":[]}"#)
        .create_async()
        .await
}

/// A create in `zone` of the record named `name`, answered with `id`.
async fn create(cf: &mut ServerGuard, zone: &str, name: &str, id: &str, times: usize) -> Mock {
    cf.mock("POST", format!("/zones/{zone}/dns_records").as_str())
        .match_body(Matcher::PartialJson(json!({"name": name})))
        .with_status(200)
        .with_body(
            json!({"success": true, "result": {
                "id": id, "name": name, "content": "home.example.com", "proxied": false
            }})
            .to_string(),
        )
        .expect(times)
        .create_async()
        .await
}

async fn delete(cf: &mut ServerGuard, zone: &str, id: &str, times: usize) -> Mock {
    cf.mock("DELETE", format!("/zones/{zone}/dns_records/{id}").as_str())
        .with_status(200)
        .with_body(r#"{"success":true}"#)
        .expect(times)
        .create_async()
        .await
}

/// Mocks that fail the test when any record write reaches Cloudflare. NPM
/// shares the mock server, so only record paths are refused.
async fn refuse_writes(cf: &mut ServerGuard) -> Vec<Mock> {
    let mut mocks = Vec::new();
    for method in ["POST", "PUT", "DELETE"] {
        mocks.push(
            cf.mock(method, Matcher::Regex("^/zones/".into()))
                .with_status(500)
                .expect(0)
                .create_async()
                .await,
        );
    }
    mocks
}

fn zoned(record: &str, zone: &str) -> Option<(String, String)> {
    Some((record.to_string(), zone.to_string()))
}

#[tokio::test]
async fn a_zone_label_picks_the_zone_and_no_label_means_the_default_zone() {
    let mut f = fixture(&["z2"]).await;
    no_marked_record(&mut f.cf, "z2", "m1/app").await;
    no_marked_record(&mut f.cf, "z", "m1/web").await;
    // The label matches the zone's name ignoring case and a trailing dot.
    let app = create(&mut f.cf, "z2", "app.example.org", "rec-app", 1).await;
    let web = create(&mut f.cf, "z", "web.example.com", "rec-web", 1).await;

    push(
        &f.reconciler,
        1,
        vec![entry("app", Some("Example.ORG.")), entry("web", None)],
    )
    .await;

    app.assert_async().await;
    web.assert_async().await;
    assert_eq!(
        storage::get_cf_dns_record(&f.pool, "m1/app").await.unwrap(),
        zoned("rec-app", "z2")
    );
    assert_eq!(
        storage::get_cf_dns_record(&f.pool, "m1/web").await.unwrap(),
        zoned("rec-web", "z")
    );
}

#[derive(Clone)]
struct LogBuffer(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuffer {
    type Writer = LogBuffer;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

#[tokio::test]
async fn a_zone_label_naming_no_managed_zone_is_a_label_error_and_creates_nothing() {
    let mut f = fixture(&["z2"]).await;
    // The service already has a record in the default zone; its labels turn
    // invalid, so the record goes the way an invalid cf.dns set's does.
    seed(&f.pool, vec![entry("app", None)]).await;
    storage::set_cf_dns_record(&f.pool, "m1/app", "rec-1", "z")
        .await
        .unwrap();
    let old = delete(&mut f.cf, "z", "rec-1", 1).await;
    let no_create =
        f.cf.mock("POST", Matcher::Regex("^/zones/".into()))
            .with_status(500)
            .expect(0)
            .create_async()
            .await;

    let logs = LogBuffer(Default::default());
    let subscriber = tracing_subscriber::fmt()
        .with_writer(logs.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    push(&f.reconciler, 31, vec![entry("app", Some("example.net"))]).await;
    drop(_guard);

    old.assert_async().await;
    no_create.assert_async().await;
    assert_eq!(
        storage::get_cf_dns_record(&f.pool, "m1/app").await.unwrap(),
        None
    );
    let logs = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(
        logs.contains("malformed docktornet labels")
            && logs.contains("zone 'example.net' is not a managed zone"),
        "expected a label error naming the zone, got: {logs:?}"
    );
}

#[tokio::test]
async fn changing_the_zone_label_moves_the_record_in_one_apply() {
    let mut f = fixture(&["z2"]).await;
    seed(&f.pool, vec![entry("app", None)]).await;
    storage::set_cf_dns_record(&f.pool, "m1/app", "rec-1", "z")
        .await
        .unwrap();
    no_marked_record(&mut f.cf, "z2", "m1/app").await;
    let created = create(&mut f.cf, "z2", "app.example.org", "rec-2", 1).await;
    let old = delete(&mut f.cf, "z", "rec-1", 1).await;

    push(&f.reconciler, 31, vec![entry("app", Some("example.org"))]).await;

    created.assert_async().await;
    old.assert_async().await;
    assert_eq!(
        storage::get_cf_dns_record(&f.pool, "m1/app").await.unwrap(),
        zoned("rec-2", "z2")
    );
    assert!(
        storage::list_pending_cf_removals(&f.pool)
            .await
            .unwrap()
            .is_empty(),
        "a zone move waits out no grace period"
    );
}

#[tokio::test]
async fn a_failed_create_in_the_new_zone_keeps_the_old_record_for_a_retry() {
    let mut f = fixture(&["z2"]).await;
    seed(&f.pool, vec![entry("app", None)]).await;
    storage::set_cf_dns_record(&f.pool, "m1/app", "rec-1", "z")
        .await
        .unwrap();
    no_marked_record(&mut f.cf, "z2", "m1/app").await;
    let failed =
        f.cf.mock("POST", "/zones/z2/dns_records")
            .with_status(500)
            .expect(1)
            .create_async()
            .await;
    let old = delete(&mut f.cf, "z", "rec-1", 0).await;

    f.reconciler.set_now(31);
    let failed_apply = f
        .reconciler
        .reconcile_snapshot(&Snapshot {
            machine_id: MachineId::new("m1").unwrap(),
            forward_host: "10.0.0.1".into(),
            taken_at: 31,
            containers: vec![entry("app", Some("example.org"))],
            agent_version: None,
        })
        .await;

    assert!(failed_apply.is_err(), "the failed create fails the apply");
    failed.assert_async().await;
    old.assert_async().await;
    assert_eq!(
        storage::get_cf_dns_record(&f.pool, "m1/app").await.unwrap(),
        zoned("rec-1", "z")
    );

    // The next pass finishes the move.
    failed.remove_async().await;
    let created = create(&mut f.cf, "z2", "app.example.org", "rec-2", 1).await;
    let old = delete(&mut f.cf, "z", "rec-1", 1).await;
    assert_eq!(f.reconciler.full_resync().await.unwrap().failed, 0);
    created.assert_async().await;
    old.assert_async().await;
    assert_eq!(
        storage::get_cf_dns_record(&f.pool, "m1/app").await.unwrap(),
        zoned("rec-2", "z2")
    );
}

#[tokio::test]
async fn drift_repair_recreates_a_record_deleted_by_hand_in_the_second_zone() {
    let mut f = fixture(&["z2"]).await;
    seed(&f.pool, vec![entry("app", Some("example.org"))]).await;
    storage::set_cf_dns_record(&f.pool, "m1/app", "rec-2", "z2")
        .await
        .unwrap();
    let gone =
        f.cf.mock("GET", "/zones/z2/dns_records/rec-2")
            .with_status(404)
            .expect(1)
            .create_async()
            .await;
    let created = create(&mut f.cf, "z2", "app.example.org", "rec-3", 1).await;

    let report = f.reconciler.full_resync().await.unwrap();

    gone.assert_async().await;
    created.assert_async().await;
    assert_eq!(report.failed, 0);
    assert_eq!(
        storage::get_cf_dns_record(&f.pool, "m1/app").await.unwrap(),
        zoned("rec-3", "z2")
    );
}

#[tokio::test]
async fn a_record_in_the_second_zone_is_deleted_from_it_after_the_grace_period() {
    let mut f = fixture(&["z2"]).await;
    seed(&f.pool, vec![entry("app", Some("example.org"))]).await;
    storage::set_cf_dns_record(&f.pool, "m1/app", "rec-2", "z2")
        .await
        .unwrap();
    let removed = delete(&mut f.cf, "z2", "rec-2", 1).await;

    push(&f.reconciler, 31, vec![]).await;
    assert_eq!(
        storage::list_pending_cf_removals(&f.pool).await.unwrap(),
        vec![(
            "m1/app".to_string(),
            "rec-2".to_string(),
            "z2".to_string(),
            1
        )]
    );
    f.reconciler.set_now(1 + GATUS_REMOVAL_GRACE_SECS + 60);
    f.reconciler.sweep_pending_removals().await.unwrap();

    removed.assert_async().await;
    assert!(
        storage::list_pending_cf_removals(&f.pool)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn records_in_a_zone_out_of_configuration_get_no_write_of_any_kind() {
    // z2 held records before it was taken out of the configuration.
    let mut f = fixture(&[]).await;
    seed(
        &f.pool,
        vec![entry("relabelled", None), entry("leaving", None)],
    )
    .await;
    for (service, record) in [("m1/relabelled", "rec-r"), ("m1/leaving", "rec-l")] {
        storage::set_cf_dns_record(&f.pool, service, record, "z2")
            .await
            .unwrap();
    }
    storage::add_pending_cf_removal(&f.pool, "m1/old", "rec-o", "z2", 1)
        .await
        .unwrap();
    let refused = refuse_writes(&mut f.cf).await;

    // `relabelled` still names z2's zone; `leaving` leaves. A service asking
    // for a managed zone gets a record there; see the stranded record tests.
    push(
        &f.reconciler,
        1 + GATUS_REMOVAL_GRACE_SECS as u64 + 60,
        vec![entry("relabelled", Some("example.org"))],
    )
    .await;
    f.reconciler.full_resync().await.unwrap();
    f.reconciler.sweep_pending_removals().await.unwrap();

    for mock in refused {
        mock.assert_async().await;
    }
    assert_eq!(
        storage::get_cf_dns_record(&f.pool, "m1/relabelled")
            .await
            .unwrap(),
        zoned("rec-r", "z2"),
        "a label error leaves a record in an unmanaged zone alone too"
    );
    let pending: Vec<(String, String)> = storage::list_pending_cf_removals(&f.pool)
        .await
        .unwrap()
        .into_iter()
        .map(|(service, record, zone, _)| (service, format!("{record}@{zone}")))
        .collect();
    assert_eq!(
        pending,
        [
            ("m1/leaving".to_string(), "rec-l@z2".to_string()),
            ("m1/old".to_string(), "rec-o@z2".to_string()),
        ],
        "both stay pending, where the audit lists them"
    );
}

#[tokio::test]
async fn a_container_whose_only_labels_name_no_managed_zone_leaves_with_a_grace_period() {
    let mut f = fixture(&["z2"]).await;
    let dns_only = |zone: Option<&str>| {
        let mut labels = labels("app", zone);
        labels.retain(|key, _| key.starts_with("docktornet.cf.dns."));
        ContainerEntry {
            name: "app".into(),
            labels,
        }
    };
    seed(&f.pool, vec![dns_only(None)]).await;
    storage::set_cf_dns_record(&f.pool, "m1/app", "rec-1", "z")
        .await
        .unwrap();
    // Within the grace period nothing is written: the record waits, as an
    // invalid cf.dns set's does.
    let refused = refuse_writes(&mut f.cf).await;

    push(&f.reconciler, 31, vec![dns_only(Some("example.net"))]).await;

    for mock in refused {
        mock.assert_async().await;
    }
    assert!(
        storage::list_services_for_machine(&f.pool, "m1")
            .await
            .unwrap()
            .is_empty(),
        "a container asking for nothing valid is no service"
    );
    assert_eq!(
        storage::list_pending_cf_removals(&f.pool).await.unwrap(),
        vec![(
            "m1/app".to_string(),
            "rec-1".to_string(),
            "z".to_string(),
            1
        )]
    );
}

/// Mocks that fail the test when any record write reaches `zone`.
async fn refuse_writes_in(cf: &mut ServerGuard, zone: &str) -> Vec<Mock> {
    let mut mocks = Vec::new();
    for method in ["POST", "PUT", "PATCH", "DELETE"] {
        mocks.push(
            cf.mock(method, Matcher::Regex(format!("^/zones/{zone}/")))
                .with_status(500)
                .expect(0)
                .create_async()
                .await,
        );
    }
    mocks
}

/// The record `id` named `name` in `zone`, as Cloudflare returns it, carrying
/// `service`'s marker.
async fn existing(cf: &mut ServerGuard, zone: &str, id: &str, name: &str, service: &str) -> Mock {
    cf.mock("GET", format!("/zones/{zone}/dns_records/{id}").as_str())
        .with_status(200)
        .with_body(
            json!({"success": true, "result": {
                "id": id, "type": "CNAME", "name": name, "content": "home.example.com",
                "proxied": false, "comment": format!("docktornet:{service}")
            }})
            .to_string(),
        )
        .create_async()
        .await
}

/// What `audit` lists under `unmanaged_zone` when `reconciler` runs it, with
/// NPM holding no host and every managed zone no record.
async fn audit_unmanaged(f: &mut Fixture, reconciler: &Reconciler) -> Vec<CfUnmanagedZone> {
    let mut mocks = vec![
        f.cf.mock("POST", "/api/tokens")
            .with_status(200)
            .with_body(r#"{"token":"tok"}"#)
            .create_async()
            .await,
        f.cf.mock("GET", "/api/nginx/proxy-hosts")
            .with_status(200)
            .with_body("[]")
            .create_async()
            .await,
    ];
    let client = reconciler.cloudflare.as_ref().unwrap();
    for zone in client.zone_ids() {
        mocks.push(
            f.cf.mock("GET", format!("/zones/{zone}/dns_records").as_str())
                .match_query(Matcher::UrlEncoded("page".into(), "1".into()))
                .with_status(200)
                .with_body(r#"{"success":true,"result":[]}"#)
                .create_async()
                .await,
        );
    }
    let sources = crate::audit::Sources {
        npm_cloudflare: Some((reconciler.npm.as_ref().unwrap(), client)),
        caddy: None,
    };
    let report = crate::audit::audit(&f.pool, &sources, crate::audit::Probe::default(), 0)
        .await
        .unwrap();
    drop(mocks);
    report.cloudflare.unwrap().unmanaged_zone
}

fn stranded_in_z2(record: &str, service: &str) -> CfUnmanagedZone {
    CfUnmanagedZone {
        id: record.into(),
        zone_id: "z2".into(),
        service_id: service.into(),
        pending: false,
        stranded: true,
    }
}

/// `m1/kept`, stored in z2 while the server manages only `z` and its labels
/// ask for the default zone, after one apply: its record `rec-new` is in `z`
/// and `rec-k` is stranded in z2. Returns the mocks refusing writes to z2.
async fn strand_kept(f: &mut Fixture) -> Vec<Mock> {
    seed(&f.pool, vec![entry("kept", None)]).await;
    storage::set_cf_dns_record(&f.pool, "m1/kept", "rec-k", "z2")
        .await
        .unwrap();
    let refused = refuse_writes_in(&mut f.cf, "z2").await;
    no_marked_record(&mut f.cf, "z", "m1/kept").await;
    let created = create(&mut f.cf, "z", "kept.example.com", "rec-new", 1).await;

    push(&f.reconciler, 31, vec![entry("kept", None)]).await;

    created.assert_async().await;
    created.remove_async().await;
    refused
}

#[tokio::test]
async fn a_service_stored_in_an_unmanaged_zone_gets_a_record_in_the_zone_its_labels_ask_for() {
    let mut f = fixture(&[]).await;
    let refused = strand_kept(&mut f).await;

    assert_eq!(
        storage::get_cf_dns_record(&f.pool, "m1/kept")
            .await
            .unwrap(),
        zoned("rec-new", "z")
    );
    assert_eq!(
        storage::list_stranded_cf_records(&f.pool).await.unwrap(),
        vec![("m1/kept".to_string(), "rec-k".to_string(), "z2".to_string())]
    );

    // Later passes verify the new record and leave the stranded one alone.
    existing(&mut f.cf, "z", "rec-new", "kept.example.com", "m1/kept").await;
    assert_eq!(f.reconciler.full_resync().await.unwrap().failed, 0);
    f.reconciler.sweep_pending_removals().await.unwrap();
    for mock in refused {
        mock.assert_async().await;
    }
    let reconciler = f.reconciler.clone();
    assert_eq!(
        audit_unmanaged(&mut f, &reconciler).await,
        vec![stranded_in_z2("rec-k", "m1/kept")]
    );
}

#[tokio::test]
async fn a_full_resync_places_the_record_an_apply_did_not() {
    // The server restarted with z2 gone; no push has come since.
    let mut f = fixture(&[]).await;
    seed(&f.pool, vec![entry("kept", None)]).await;
    storage::set_cf_dns_record(&f.pool, "m1/kept", "rec-k", "z2")
        .await
        .unwrap();
    let refused = refuse_writes_in(&mut f.cf, "z2").await;
    no_marked_record(&mut f.cf, "z", "m1/kept").await;
    let created = create(&mut f.cf, "z", "kept.example.com", "rec-new", 1).await;

    let report = f.reconciler.full_resync().await.unwrap();

    created.assert_async().await;
    for mock in refused {
        mock.assert_async().await;
    }
    assert_eq!(report.failed, 0);
    assert_eq!(
        storage::get_cf_dns_record(&f.pool, "m1/kept")
            .await
            .unwrap(),
        zoned("rec-new", "z")
    );
    assert_eq!(
        storage::list_stranded_cf_records(&f.pool)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn a_stranded_record_is_deleted_once_its_zone_is_managed_again() {
    let mut f = fixture(&[]).await;
    drop(strand_kept(&mut f).await);

    // The operator manages z2 again. The sweep deletes the stranded record,
    // and a 404 counts as deleted.
    storage::add_stranded_cf_record(&f.pool, "m1/gone", "rec-g", "z2")
        .await
        .unwrap();
    let managed = reconciler_for(&f.pool, &f.dir, &f.cf, &["z2"]);
    let stranded = delete(&mut f.cf, "z2", "rec-k", 1).await;
    let gone =
        f.cf.mock("DELETE", "/zones/z2/dns_records/rec-g")
            .with_status(404)
            .expect(1)
            .create_async()
            .await;
    let live = delete(&mut f.cf, "z", "rec-new", 0).await;

    let report = managed.sweep_pending_removals().await.unwrap();

    stranded.assert_async().await;
    gone.assert_async().await;
    live.assert_async().await;
    assert_eq!(report.failed, 0);
    assert!(
        storage::list_stranded_cf_records(&f.pool)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        storage::get_cf_dns_record(&f.pool, "m1/kept")
            .await
            .unwrap(),
        zoned("rec-new", "z")
    );
    assert_eq!(audit_unmanaged(&mut f, &managed).await, vec![]);
}

#[tokio::test]
async fn a_full_resync_deletes_a_stranded_record_too() {
    let mut f = fixture(&[]).await;
    drop(strand_kept(&mut f).await);
    let managed = reconciler_for(&f.pool, &f.dir, &f.cf, &["z2"]);
    existing(&mut f.cf, "z", "rec-new", "kept.example.com", "m1/kept").await;
    let stranded = delete(&mut f.cf, "z2", "rec-k", 1).await;

    assert_eq!(managed.full_resync().await.unwrap().failed, 0);

    stranded.assert_async().await;
    assert!(
        storage::list_stranded_cf_records(&f.pool)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn a_stranded_record_outlives_its_service() {
    let mut f = fixture(&[]).await;
    let refused = strand_kept(&mut f).await;

    // The service leaves: its live record goes after the grace period.
    let live = delete(&mut f.cf, "z", "rec-new", 1).await;
    push(&f.reconciler, 61, vec![]).await;
    f.reconciler.set_now(61 + GATUS_REMOVAL_GRACE_SECS + 60);
    f.reconciler.sweep_pending_removals().await.unwrap();
    live.assert_async().await;
    for mock in refused {
        mock.assert_async().await;
    }
    assert!(
        storage::list_pending_cf_removals(&f.pool)
            .await
            .unwrap()
            .is_empty()
    );
    let reconciler = f.reconciler.clone();
    assert_eq!(
        audit_unmanaged(&mut f, &reconciler).await,
        vec![stranded_in_z2("rec-k", "m1/kept")]
    );

    // The stranded one waits for its zone.
    let managed = reconciler_for(&f.pool, &f.dir, &f.cf, &["z2"]);
    let stranded = delete(&mut f.cf, "z2", "rec-k", 1).await;
    managed.sweep_pending_removals().await.unwrap();
    stranded.assert_async().await;
    assert!(
        storage::list_stranded_cf_records(&f.pool)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn a_service_back_within_grace_restores_its_record_and_strands_it() {
    // `back` left with its record in z2, which is now unmanaged, and returns.
    let mut f = fixture(&[]).await;
    storage::add_pending_cf_removal(&f.pool, "m1/back", "rec-b", "z2", 1)
        .await
        .unwrap();
    let refused = refuse_writes_in(&mut f.cf, "z2").await;
    no_marked_record(&mut f.cf, "z", "m1/back").await;
    let created = create(&mut f.cf, "z", "back.example.com", "rec-new", 1).await;

    push(&f.reconciler, 31, vec![entry("back", None)]).await;

    created.assert_async().await;
    for mock in refused {
        mock.assert_async().await;
    }
    assert_eq!(
        storage::get_cf_dns_record(&f.pool, "m1/back")
            .await
            .unwrap(),
        zoned("rec-new", "z")
    );
    assert!(
        storage::list_pending_cf_removals(&f.pool)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        storage::list_stranded_cf_records(&f.pool).await.unwrap(),
        vec![("m1/back".to_string(), "rec-b".to_string(), "z2".to_string())]
    );
}

#[tokio::test]
async fn a_stranded_record_adopted_again_as_the_live_record_is_forgotten_not_deleted() {
    // z2 is managed again and `kept` is relabelled for it before the sweep:
    // the move adopts the stranded record by its marker.
    let mut f = fixture(&[]).await;
    drop(strand_kept(&mut f).await);
    let managed = reconciler_for(&f.pool, &f.dir, &f.cf, &["z2"]);
    f.cf.mock("GET", "/zones/z2/dns_records")
        .match_query(Matcher::UrlEncoded(
            "comment.exact".into(),
            "docktornet:m1/kept".into(),
        ))
        .with_status(200)
        .with_body(
            json!({"success": true, "result": [{
                "id": "rec-k", "type": "CNAME", "name": "kept.example.org",
                "content": "home.example.com", "proxied": false,
                "comment": "docktornet:m1/kept"
            }]})
            .to_string(),
        )
        .create_async()
        .await;
    let old = delete(&mut f.cf, "z", "rec-new", 1).await;
    let adopted = delete(&mut f.cf, "z2", "rec-k", 0).await;

    push(&managed, 61, vec![entry("kept", Some("example.org"))]).await;
    managed.sweep_pending_removals().await.unwrap();

    old.assert_async().await;
    adopted.assert_async().await;
    assert_eq!(
        storage::get_cf_dns_record(&f.pool, "m1/kept")
            .await
            .unwrap(),
        zoned("rec-k", "z2")
    );
    assert!(
        storage::list_stranded_cf_records(&f.pool)
            .await
            .unwrap()
            .is_empty()
    );
}
