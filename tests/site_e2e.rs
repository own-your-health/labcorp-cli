//! The portal reads end to end, in-process, against a loopback server that
//! answers with the synthetic fixtures in `tests/fixtures/site/` (their
//! README has the household) and plays Okta's renewal. The session is
//! built in the test and a renewed one is kept in memory (`Kept`), or in a
//! vault under a temp dir whose key is held in memory: no keychain item is
//! read or written, and nothing is contacted beyond 127.0.0.1.

use std::collections::HashMap;
use std::io::{BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use labcorp::app::Config;
use labcorp::client::{Client, Endpoints, Keep, Stored};
use labcorp::commands::{self, Site};
use labcorp::session::{Session, SessionStore};
use pk_cli_auth::vault::{KeyStore, MemoryKeys, Vault};
use pk_cli_config::profile::{ProfileName, Profiles, StoredProfile, NEWER_KEY};
use pk_cli_core::{CliError, Reason};
use pk_cli_secrets::Secret;
use pk_med_records::version::{decide, Filing};
use pk_med_records::{Header as StreamHeader, Item, Provenance, RawResource, RecordsReader, StreamError, Trailer};
use serde_json::Value;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/site");
const AGENT: &str = "Mozilla/5.0 (synthetic test browser)";
/// The bearer the server accepts before a renewal, and the one Okta's
/// renewal hands out.
const LIVE: &str = "dummy-live-token";
const RENEWED: &str = "dummy-renewed-token";
/// The Okta cookie whose session still lasts, and one whose has ended.
const OKTA_LIVE: &str = "idx=dummy-okta-live; DT=dummy-device";
const OKTA_ENDED: &str = "idx=dummy-okta-ended; DT=dummy-device";
/// The API session cookie the server accepts, the one its sign-in sets, and
/// one whose session has ended.
const API_LIVE: &str = "patientPortalSessionId=dummy-api-live";
const API_OPENED: &str = "patientPortalSessionId=dummy-api-opened";
/// The cookie the server's `n`th API sign-in sets after a test ended the
/// first ones (`Server::end_api_sessions`).
fn api_opened_nth(n: usize) -> String {
    format!("{API_OPENED}-{n}")
}
const API_ENDED: &str = "patientPortalSessionId=dummy-api-ended";
/// A PDF as `verify_pdf` sees one; never a tracked file.
const PDF: &[u8] = b"%PDF-1.4\n% SYNTHETIC TEST DATA - NOT A REAL REPORT\n%%EOF\n";

fn fixture(name: &str) -> String {
    std::fs::read_to_string(format!("{FIXTURES}/{name}")).unwrap()
}

#[derive(Debug, Clone)]
struct Seen {
    method: String,
    target: String,
    headers: HashMap<String, String>,
    body: String,
}

/// After this many requests, answer the API reads whose path holds `path`
/// (every one, without) with this status. A 429 carries `Retry-After`.
#[derive(Clone)]
struct Fault {
    after: usize,
    status: u16,
    path: Option<String>,
    /// `path` is the whole path, not a part of it.
    exact: bool,
}

/// How the server answers, set by a test before it reads.
#[derive(Clone)]
struct Plan {
    faults: Vec<Fault>,
    /// The fixture `/protected/patients/current` answers.
    account: &'static str,
    /// The status the results list gives SYNR00000001's one ordered test,
    /// in place of the fixture's.
    item_status: Option<&'static str>,
    /// The bytes every report PDF answers.
    pdf: &'static [u8],
    /// When set, the API sign-in hands out numbered cookies and the API
    /// accepts only those numbered at least this: the earlier ones ended.
    api_sessions_from: Option<usize>,
}

struct Server {
    base: String,
    seen: Arc<Mutex<Vec<Seen>>>,
    plan: Arc<Mutex<Plan>>,
}

impl Server {
    fn start() -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let plan = Arc::new(Mutex::new(Plan {
            faults: Vec::new(),
            account: "account.json",
            item_status: None,
            pdf: PDF,
            api_sessions_from: None,
        }));
        let (s, f) = (seen.clone(), plan.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let (s, f) = (s.clone(), f.clone());
                std::thread::spawn(move || serve(stream, &s, &f));
            }
        });
        Server { base, seen, plan }
    }

    fn endpoints(&self) -> Endpoints {
        Endpoints {
            api_base: self.base.clone(),
            issuer: format!("{}/oauth2/default", self.base),
        }
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    fn paths(&self) -> Vec<String> {
        self.seen().into_iter().map(|s| s.target).collect()
    }

    fn fail_after(&self, after: usize, status: u16) {
        self.plan.lock().unwrap().faults.push(Fault {
            after,
            status,
            path: None,
            exact: false,
        });
    }

    /// End every API session the server's sign-in handed out before its
    /// `n`th.
    fn end_api_sessions(&self, n: usize) {
        self.plan.lock().unwrap().api_sessions_from = Some(n);
    }

    fn fail_path(&self, path: &str, status: u16, exact: bool) {
        self.plan.lock().unwrap().faults.push(Fault {
            after: 0,
            status,
            path: Some(path.into()),
            exact,
        });
    }

    fn account(&self, fixture: &'static str) {
        self.plan.lock().unwrap().account = fixture;
    }

    fn item_status(&self, status: &'static str, pdf: &'static [u8]) {
        let mut plan = self.plan.lock().unwrap();
        plan.item_status = Some(status);
        plan.pdf = pdf;
    }
}

fn respond(stream: &mut TcpStream, status: u16, headers: &[(&str, String)], body: &[u8]) {
    let mut head = format!(
        "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
}

fn json(stream: &mut TcpStream, status: u16, body: &str) {
    respond(
        stream,
        status,
        &[("Content-Type", "application/json".into())],
        body.as_bytes(),
    );
}

fn query(target: &str, key: &str) -> Option<String> {
    let q = target.split_once('?')?.1;
    q.split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == key)
        .map(|(_, v)| v.to_string())
}

fn serve(mut stream: TcpStream, seen: &Mutex<Vec<Seen>>, plan: &Mutex<Plan>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if reader.read(&mut byte).unwrap_or(0) != 1 {
            return;
        }
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head).to_string();
    let mut lines = head.lines();
    let mut first = lines.next().unwrap_or("").split(' ');
    let method = first.next().unwrap_or("").to_string();
    let target = first.next().unwrap_or("").to_string();
    let headers: HashMap<String, String> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    let len: usize = headers.get("content-length").and_then(|l| l.parse().ok()).unwrap_or(0);
    let mut body = vec![0u8; len];
    let _ = reader.read_exact(&mut body);
    let body = String::from_utf8_lossy(&body).to_string();
    let n = {
        let mut s = seen.lock().unwrap();
        s.push(Seen {
            method: method.clone(),
            target: target.clone(),
            headers: headers.clone(),
            body: body.clone(),
        });
        s.len()
    };
    let path = target.split('?').next().unwrap_or("").to_string();

    let plan = plan.lock().unwrap().clone();
    let fault = plan.faults.iter().find(|f| {
        n > f.after
            && match f.path.as_deref() {
                // A fault for every read leaves Okta alone.
                None => !path.starts_with("/oauth2/"),
                Some(p) if f.exact => path == p,
                Some(p) => path.contains(p),
            }
    });
    if let Some(f) = fault {
        let mut extra = vec![("Content-Type", "application/json".to_string())];
        if f.status == 429 {
            extra.push(("Retry-After", "30".into()));
        }
        respond(&mut stream, f.status, &extra, br#"{"message":"dummy refusal"}"#);
        return;
    }

    // Okta.
    if path == "/oauth2/default/v1/authorize" {
        let state = query(&target, "state").unwrap_or_default();
        let cookie = headers.get("cookie").cloned().unwrap_or_default();
        let location = if cookie.contains("idx=dummy-okta-live") {
            format!("https://patient.labcorp.com/callback?code=dummy-code&state={state}")
        } else {
            format!("https://patient.labcorp.com/callback?state={state}&error=login_required&error_description=x")
        };
        respond(
            &mut stream,
            302,
            &[
                ("Location", location),
                ("Set-Cookie", "idx=dummy-okta-live; Path=/; Secure; HttpOnly".into()),
            ],
            b"",
        );
        return;
    }
    if path == "/oauth2/default/v1/token" {
        if !body.contains("code=dummy-code") || !body.contains("code_verifier=") {
            json(&mut stream, 400, r#"{"error":"invalid_grant"}"#);
            return;
        }
        json(
            &mut stream,
            200,
            &format!(
                r#"{{"access_token":"{RENEWED}","token_type":"Bearer","expires_in":3600,"scope":"openid profile email"}}"#
            ),
        );
        return;
    }

    // The portal API.
    let auth = headers.get("authorization").cloned().unwrap_or_default();
    if auth != format!("Bearer {LIVE}") && auth != format!("Bearer {RENEWED}") {
        json(&mut stream, 401, r#"{"message":"Unauthorized"}"#);
        return;
    }
    if path == "/protected/patients/current/login" {
        if method != "POST" {
            json(&mut stream, 405, "{}");
            return;
        }
        let opened = match plan.api_sessions_from {
            Some(_) => api_opened_nth(seen.lock().unwrap().iter().filter(|s| s.target == path).count()),
            None => API_OPENED.to_string(),
        };
        respond(
            &mut stream,
            200,
            &[
                ("Content-Type", "application/json".into()),
                ("Set-Cookie", format!("{opened}; Path=/; Secure; HttpOnly")),
            ],
            b"{}",
        );
        return;
    }
    if method != "GET" {
        json(&mut stream, 405, "{}");
        return;
    }
    let cookie = headers.get("cookie").cloned().unwrap_or_default();
    let origin = headers.get("origin").map(String::as_str) == Some("https://patient.labcorp.com");
    let live = |c: &str| match plan.api_sessions_from {
        Some(from) => c
            .strip_prefix(&format!("{API_OPENED}-"))
            .and_then(|n| n.parse::<usize>().ok())
            .is_some_and(|n| n >= from),
        None => c == API_LIVE || c == API_OPENED,
    };
    if !origin || !cookie.split("; ").any(live) {
        json(&mut stream, 403, r#"{"message": "Unauthorized access", "error": ""}"#);
        return;
    }
    match path.as_str() {
        "/protected/patients/current" => json(&mut stream, 200, &fixture(plan.account)),
        "/protected/patients/current/linkedAccounts" => json(&mut stream, 200, &fixture("linked-accounts.json")),
        "/protected/patients/current/linkedAccounts/results/headers/all" => {
            json(&mut stream, 200, &results_list(&plan))
        }
        p => {
            let tail = p.rsplit("/results/").next().unwrap_or("");
            if let Some(id) = tail.strip_suffix("/pdf") {
                if id == "SYNR00000003" {
                    respond(
                        &mut stream,
                        200,
                        &[("Content-Type", "text/html".into())],
                        b"<html><body>dummy error page</body></html>",
                    );
                } else {
                    respond(
                        &mut stream,
                        200,
                        &[("Content-Type", "application/pdf".into())],
                        plan.pdf,
                    );
                }
                return;
            }
            match std::fs::read_to_string(format!("{FIXTURES}/result-{tail}.json")) {
                Ok(text) => json(&mut stream, 200, &text),
                Err(_) => json(&mut stream, 404, r#"{"message":"Not Found"}"#),
            }
        }
    }
}

/// The results list, with the planned status set on one field.
fn results_list(plan: &Plan) -> String {
    let mut list: Value = serde_json::from_str(&fixture("headers-all.json")).unwrap();
    if let Some(status) = plan.item_status {
        let header = list
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|h| h["id"] == "SYNR00000001")
            .unwrap();
        header["itemStatuses"]["000001"]["status"] = status.into();
        header["completedTests"] = u8::from(status == "FINAL").into();
    }
    list.to_string()
}

/// A kept session: its access token, renewal time, Okta cookies and API
/// cookies.
type KeptSession = (String, Option<String>, Option<String>, Option<String>);

/// The sessions a client kept.
#[derive(Default)]
struct Kept(Mutex<Vec<KeptSession>>);

impl Keep for Kept {
    fn keep(&self, s: &Session) -> Result<(), CliError> {
        self.0.lock().unwrap().push((
            s.access_token.expose().to_string(),
            s.renewed_at.clone(),
            s.okta_cookies.as_ref().map(|c| c.expose().to_string()),
            s.api_cookies.as_ref().map(|c| c.expose().to_string()),
        ));
        Ok(())
    }
}

fn session(token: &str, expires_at: u64, okta: Option<&str>) -> Session {
    Session {
        access_token: Secret::new(token.to_string()),
        expires_at,
        okta_cookies: okta.map(|c| Secret::new(c.to_string())),
        api_cookies: Some(Secret::new(API_LIVE.to_string())),
        user_agent: Some(AGENT.into()),
        captured_at: "2026-01-01T00:00:00Z".into(),
        renewed_at: None,
    }
}

const FAR: u64 = 4_102_444_800;

fn profile() -> ProfileName {
    ProfileName::parse("home").unwrap()
}

/// The profile `home` as a release before v0.3.0 added it.
fn home() -> StoredProfile {
    let profiles: Profiles = serde_json::from_str(r#"{"home":{}}"#).unwrap();
    profiles.stored(&profile()).unwrap()
}

/// One person's export from the server, read back.
struct Exported {
    header: StreamHeader,
    resources: Vec<Value>,
    trailer: Trailer,
    warnings: Vec<String>,
}

fn export_since(server: &Server, s: Session, kept: &Kept, who: &str, since: Option<&str>) -> Exported {
    let client = Client::new(&profile(), s, kept, server.endpoints()).unwrap();
    let mut site = Site::new(client, true);
    let people = site.household().unwrap();
    let p = people.iter().find(|p| p.id == who).unwrap().clone();
    let headers = site.headers().unwrap();
    let mut out = Vec::new();
    let finished = commands::stream(&mut site, &people, &p, headers, since, true, &mut out).unwrap();
    let mut reader = RecordsReader::new(std::io::Cursor::new(out));
    let header = reader.header().unwrap().clone();
    let mut resources = Vec::new();
    for item in reader.by_ref() {
        match item {
            Ok(Item::Resource(r)) => resources.push(r.value().unwrap()),
            Ok(Item::Trailer(_)) => {}
            // An incomplete stream ends in `Incomplete`, every resource
            // before it yielded.
            Err(StreamError::Incomplete { .. }) if !finished.trailer.complete => break,
            Err(e) => panic!("{e}"),
        }
    }
    Exported {
        header,
        resources,
        trailer: finished.trailer,
        warnings: site.warnings,
    }
}

/// The patient id labcorp derives for the person Labcorp knows by `id`.
fn patient_id(id: &str) -> String {
    labcorp::fhir::patient_id(&labcorp::portal::Person {
        id: id.into(),
        kind: labcorp::portal::Kind::Account,
        linked_id: None,
        first_name: None,
        middle_name: None,
        last_name: None,
        birth_date: None,
        gender: None,
        label: None,
    })
}

/// The resources and the trailer of one person's whole export.
fn export(server: &Server, s: Session, kept: &Kept, who: &str) -> (Vec<Value>, Trailer) {
    let e = export_since(server, s, kept, who, None);
    (e.resources, e.trailer)
}

fn ids<'a>(resources: &'a [Value], kind: &str) -> Vec<&'a str> {
    of(resources, kind).iter().filter_map(|r| r["id"].as_str()).collect()
}

fn skips(t: &Trailer) -> Vec<(String, String)> {
    t.skipped
        .iter()
        .map(|s| (s.id.clone().unwrap_or_default(), s.code.clone()))
        .collect()
}

fn of<'a>(resources: &'a [Value], kind: &str) -> Vec<&'a Value> {
    resources.iter().filter(|r| r["resourceType"] == kind).collect()
}

#[test]
fn an_export_carries_the_persons_results_values_and_pdfs() {
    let server = Server::start();
    let kept = Kept::default();
    let (rs, trailer) = export(&server, session(LIVE, FAR, Some(OKTA_LIVE)), &kept, "SYNP000001");
    assert!(trailer.complete, "{trailer:?}");
    let counts: Vec<(String, u64)> = trailer.counts.iter().map(|(k, v)| (k.clone(), *v)).collect();
    assert_eq!(
        counts,
        [
            ("Binary".into(), 1),
            ("DiagnosticReport".into(), 3),
            ("DocumentReference".into(), 1),
            ("Observation".into(), 9),
            ("Organization".into(), 1),
            ("Patient".into(), 1),
        ]
    );
    // Oldest collection first: the error page served for a PDF is skipped
    // as not a PDF; the upcoming result is skipped until it has values.
    let skipped: Vec<(String, String)> = trailer
        .skipped
        .iter()
        .map(|s| (s.id.clone().unwrap_or_default(), s.code.clone()))
        .collect();
    assert_eq!(
        skipped,
        [
            ("lcb-SYNR00000003".into(), "verify_failed".into()),
            ("lcr-SYNR00000002".into(), "not_ready".into()),
        ]
    );
    for r in &rs {
        assert_eq!(r["meta"]["source"], "labcorp:portal", "{}", r["resourceType"]);
    }
    let patient = of(&rs, "Patient")[0];
    assert_eq!(patient["id"].as_str(), Some(patient_id("SYNP000001").as_str()));
    // A digest of Labcorp's id, never the id itself.
    assert!(!patient["id"].as_str().unwrap().contains("SYNP"), "{}", patient["id"]);
    assert_eq!(patient["birthDate"], "1990-01-01");
    let reports = of(&rs, "DiagnosticReport");
    let r1 = reports.iter().find(|r| r["id"] == "lcr-SYNR00000001").unwrap();
    assert_eq!(r1["status"], "final");
    assert_eq!(r1["effectiveDateTime"], "2026-03-04");
    assert_eq!(r1["presentedForm"][0]["url"], "Binary/lcb-SYNR00000001");
    assert_eq!(r1["result"].as_array().unwrap().len(), 1);
    let r3 = reports.iter().find(|r| r["id"] == "lcr-SYNR00000003").unwrap();
    assert!(r3.get("presentedForm").is_none());
    let obs = of(&rs, "Observation");
    let a = obs
        .iter()
        .find(|o| o["id"] == "lco-SYNR00000001-000001-000002")
        .unwrap();
    assert_eq!(a["interpretation"][0]["coding"][0]["code"], "H");
    let b = obs
        .iter()
        .find(|o| o["id"] == "lco-SYNR00000001-000001-000003")
        .unwrap();
    assert_eq!(b["valueQuantity"]["comparator"], "<");
    assert_eq!(b["note"].as_array().unwrap().len(), 2);
    let d = obs
        .iter()
        .find(|o| o["id"] == "lco-SYNR00000007-000010-000011")
        .unwrap();
    assert_eq!(d["dataAbsentReason"]["text"], "Test Not Performed");
    let binary = of(&rs, "Binary")[0];
    assert_eq!(binary["contentType"], "application/pdf");
    // Every request was a GET with the bearer, the API's cookie and the
    // browser's user agent; no Okta request was needed.
    for s in server.seen() {
        assert_eq!(s.method, "GET", "{}", s.target);
        assert_eq!(s.headers["authorization"], format!("Bearer {LIVE}"));
        assert_eq!(s.headers["cookie"], API_LIVE);
        assert_eq!(s.headers["user-agent"], AGENT);
        assert_eq!(s.headers["origin"], "https://patient.labcorp.com");
        assert!(!s.target.starts_with("/oauth2"));
    }
    assert!(kept.0.lock().unwrap().is_empty(), "nothing renewed, nothing kept");
}

#[test]
fn a_spelled_value_keeps_its_spelling() {
    let server = Server::start();
    let kept = Kept::default();
    let client = Client::new(&profile(), session(LIVE, FAR, None), &kept, server.endpoints()).unwrap();
    let mut site = Site::new(client, true);
    let people = site.household().unwrap();
    let headers = site.headers().unwrap();
    let mut out = Vec::new();
    commands::stream(&mut site, &people, &people[0], headers, None, false, &mut out).unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains(r#""valueQuantity":{"value":1.50,"unit":"mg/dL"}"#));
    assert!(text.contains(r#""low":{"value":0.50,"unit":"mg/dL"}"#));
    assert!(!text.contains("labcorp-number"));
}

#[test]
fn dependents_and_linked_accounts_are_read_under_their_own_paths() {
    let server = Server::start();
    let kept = Kept::default();
    let (rs, t) = export(&server, session(LIVE, FAR, None), &kept, "SYNP000002");
    assert!(t.complete);
    assert_eq!(of(&rs, "DiagnosticReport").len(), 1);
    let (rs, t) = export(&server, session(LIVE, FAR, None), &kept, "SYNP000003");
    assert!(t.complete);
    assert_eq!(of(&rs, "Patient")[0]["name"][0]["given"][0], "Jordan");
    let paths = server.paths();
    assert!(paths.contains(&"/protected/patients/current/linkedAccounts/results/SYNR00000004".to_string()));
    assert!(paths.contains(&"/protected/patients/current/linkedAccounts/SYNL000003/results/SYNR00000005".to_string()));
    // The linked account still waiting on its owner is not read.
    assert!(!paths.iter().any(|p| p.contains("SYNL000004")));
}

#[test]
fn an_expired_token_is_renewed_from_oktas_session_and_kept() {
    let server = Server::start();
    let kept = Kept::default();
    let (_, t) = export(
        &server,
        session("dummy-old-token", 1, Some(OKTA_LIVE)),
        &kept,
        "SYNP000001",
    );
    assert!(t.complete, "{t:?}");
    let seen = server.seen();
    let authorize = seen
        .iter()
        .find(|s| s.target.starts_with("/oauth2/default/v1/authorize"))
        .unwrap();
    for (k, v) in [
        ("prompt", "none"),
        ("response_type", "code"),
        ("client_id", "0oaympyx2kMM41A140x7"),
        ("code_challenge_method", "S256"),
        ("response_mode", "query"),
    ] {
        assert_eq!(query(&authorize.target, k).as_deref(), Some(v), "{k}");
    }
    assert_eq!(authorize.headers["cookie"], OKTA_LIVE);
    let token = seen.iter().find(|s| s.target == "/oauth2/default/v1/token").unwrap();
    assert_eq!(token.method, "POST");
    assert!(token.body.contains("grant_type=authorization_code"));
    // Every API read went with the renewed token.
    for s in seen.iter().filter(|s| s.target.starts_with("/protected")) {
        assert_eq!(s.headers["authorization"], format!("Bearer {RENEWED}"));
    }
    let kept = kept.0.lock().unwrap();
    assert_eq!(kept.len(), 1, "one renewal, kept once");
    assert_eq!(kept[0].0, RENEWED);
    assert!(kept[0].1.is_some(), "renewed_at is set");
    assert!(kept[0].2.as_deref().unwrap().contains("idx=dummy-okta-live"));
}

#[test]
fn a_refused_token_is_renewed_once_and_the_read_retried() {
    let server = Server::start();
    let kept = Kept::default();
    let (_, t) = export(
        &server,
        session("dummy-stale-token", FAR, Some(OKTA_LIVE)),
        &kept,
        "SYNP000001",
    );
    assert!(t.complete);
    let seen = server.seen();
    assert_eq!(seen[0].headers["authorization"], "Bearer dummy-stale-token");
    // The refused read, the API sign-in it refused too, Okta's renewal, the
    // API sign-in with the new token, and the read again.
    let steps: Vec<_> = seen
        .iter()
        .take(6)
        .map(|s| format!("{} {}", s.method, s.target.split('?').next().unwrap()))
        .collect();
    assert_eq!(
        steps,
        [
            "GET /protected/patients/current",
            "POST /protected/patients/current/login",
            "GET /oauth2/default/v1/authorize",
            "POST /oauth2/default/v1/token",
            "POST /protected/patients/current/login",
            "GET /protected/patients/current",
        ]
    );
    assert_eq!(seen.iter().filter(|s| s.target.contains("/v1/token")).count(), 1);
    let kept = kept.0.lock().unwrap();
    assert_eq!(kept.len(), 2, "the renewed token, then the new API session");
    assert_eq!(kept[1].0, RENEWED);
    assert_eq!(kept[1].3.as_deref(), Some(API_OPENED));
}

/// The API judges a read by its session cookie: with none stored, the
/// client opens a session the way the web app does before its first read.
#[test]
fn a_session_without_the_api_cookie_opens_one_first() {
    let server = Server::start();
    let kept = Kept::default();
    let mut s = session(LIVE, FAR, Some(OKTA_LIVE));
    s.api_cookies = None;
    let (_, t) = export(&server, s, &kept, "SYNP000001");
    assert!(t.complete);
    let seen = server.seen();
    assert_eq!(seen[0].method, "POST");
    assert_eq!(seen[0].target, "/protected/patients/current/login");
    assert_eq!(seen[0].headers["authorization"], format!("Bearer {LIVE}"));
    assert_eq!(seen[0].body, "");
    assert_eq!(seen.iter().filter(|s| s.method == "POST").count(), 1);
    for s in seen.iter().skip(1) {
        assert_eq!(s.headers["cookie"], API_OPENED);
    }
    assert!(!seen.iter().any(|s| s.target.contains("/oauth2/")), "no renewal");
    let kept = kept.0.lock().unwrap();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].3.as_deref(), Some(API_OPENED));
}

/// An API session that ended (answered 403) is opened again once with the
/// same token, without asking Okta, and the read retried.
#[test]
fn an_ended_api_session_is_opened_again_and_the_read_retried() {
    let server = Server::start();
    let kept = Kept::default();
    let mut s = session(LIVE, FAR, Some(OKTA_LIVE));
    s.api_cookies = Some(Secret::new(API_ENDED.to_string()));
    let (_, t) = export(&server, s, &kept, "SYNP000001");
    assert!(t.complete);
    let seen = server.seen();
    assert_eq!(seen[0].headers["cookie"], API_ENDED);
    assert_eq!(seen[1].target, "/protected/patients/current/login");
    assert_eq!(seen[2].headers["cookie"], API_OPENED);
    assert_eq!(seen.iter().filter(|s| s.method == "POST").count(), 1);
    assert!(!seen.iter().any(|s| s.target.contains("/oauth2/")), "no renewal");
}

/// A 403 that a new API session does not cure is the account's: exit 3,
/// after one API sign-in.
#[test]
fn a_403_after_a_new_api_session_is_exit_3() {
    let server = Server::start();
    server.fail_path("/protected/patients/current", 403, true);
    let kept = Kept::default();
    let client = Client::new(
        &profile(),
        session(LIVE, FAR, Some(OKTA_LIVE)),
        &kept,
        server.endpoints(),
    )
    .unwrap();
    let mut site = Site::new(client, true);
    let e = site.household().err().unwrap();
    assert_eq!(e.exit_code(), 3);
    let seen = server.seen();
    assert_eq!(seen.iter().filter(|s| s.method == "POST").count(), 1);
    assert_eq!(seen.len(), 3, "the read, one API sign-in, the read again");
}

#[test]
fn an_ended_okta_session_is_exit_3_naming_the_sign_in() {
    let server = Server::start();
    let kept = Kept::default();
    let client = Client::new(
        &profile(),
        session("dummy-old-token", 1, Some(OKTA_ENDED)),
        &kept,
        server.endpoints(),
    )
    .unwrap();
    let mut site = Site::new(client, true);
    let e = site.household().err().unwrap();
    assert_eq!(e.exit_code(), 3);
    assert!(e.remedy().unwrap().contains("auth login --browser --profile home"));
    assert!(!e.to_string().contains("dummy"), "{e}");
    assert!(kept.0.lock().unwrap().is_empty());
    // No session to renew from at all is the same.
    let client = Client::new(
        &profile(),
        session("dummy-old-token", 1, None),
        &kept,
        server.endpoints(),
    )
    .unwrap();
    let e = Site::new(client, true).household().err().unwrap();
    assert_eq!(e.exit_code(), 3);
}

#[test]
fn a_refusal_partway_ends_the_stream_incomplete_with_its_error() {
    let server = Server::start();
    let kept = Kept::default();
    // The household and the list read; then every read is refused, and
    // Okta's session has ended, so the renewal fails too.
    server.fail_after(3, 401);
    let (rs, t) = export(&server, session(LIVE, FAR, Some(OKTA_ENDED)), &kept, "SYNP000001");
    assert!(!t.complete);
    let err = t.error.as_ref().unwrap();
    assert_eq!(err.code, "auth");
    assert_eq!(err.exit_code, Some(3));
    assert_eq!(of(&rs, "DiagnosticReport").len(), 0);
    assert_eq!(of(&rs, "Patient").len(), 1);
}

#[test]
fn a_server_error_skips_that_result_and_goes_on() {
    let server = Server::start();
    let kept = Kept::default();
    server.fail_after(3, 503);
    let (_, t) = export(&server, session(LIVE, FAR, None), &kept, "SYNP000001");
    assert!(t.complete);
    let codes: Vec<&str> = t.skipped.iter().map(|s| s.code.as_str()).collect();
    // Oldest collection first: three results refused, the upcoming one not
    // read at all.
    assert_eq!(codes, ["upstream", "upstream", "upstream", "not_ready"]);
}

#[test]
fn api_paths_stay_on_the_portal_api() {
    let server = Server::start();
    let kept = Kept::default();
    let client = Client::new(&profile(), session(LIVE, FAR, None), &kept, server.endpoints()).unwrap();
    assert!(client.url("https://example.com/protected").is_err());
    assert!(client.url("/protected/../x").is_err());
    assert_eq!(
        client.url("/protected/patients/current").unwrap(),
        format!("{}/protected/patients/current", server.base)
    );
}

#[test]
fn since_takes_results_reported_or_collected_from_that_day_and_the_undated() {
    let server = Server::start();
    let kept = Kept::default();
    // SYNR00000001 was collected the day before and reported on the day;
    // SYNR00000002 is collected later (not ready); the others are older.
    let e = export_since(
        &server,
        session(LIVE, FAR, None),
        &kept,
        "SYNP000001",
        Some("2026-03-05"),
    );
    assert!(e.trailer.complete);
    assert_eq!(ids(&e.resources, "DiagnosticReport"), ["lcr-SYNR00000001"]);
    assert_eq!(skips(&e.trailer), [("lcr-SYNR00000002".into(), "not_ready".into())]);
    assert_eq!(ids(&e.resources, "Patient"), [patient_id("SYNP000001").as_str()]);
    assert_eq!(e.header.since.as_deref(), Some("2026-03-05"));
    assert_eq!(e.header.since_unbounded, ["Organization", "Patient"]);
    // A day after both of SYNR00000001's leaves it out.
    let e = export_since(
        &server,
        session(LIVE, FAR, None),
        &kept,
        "SYNP000001",
        Some("2026-03-06"),
    );
    assert!(ids(&e.resources, "DiagnosticReport").is_empty());
    // A result with no date at all is kept, since nothing says it is older.
    let e = export_since(
        &server,
        session(LIVE, FAR, None),
        &kept,
        "SYNP000002",
        Some("2026-03-05"),
    );
    assert!(ids(&e.resources, "DiagnosticReport").is_empty());
    assert_eq!(skips(&e.trailer), [("lcr-SYNR00000006".into(), "not_ready".into())]);
    // Without --since the header says nothing of one.
    let e = export_since(&server, session(LIVE, FAR, None), &kept, "SYNP000002", None);
    assert_eq!(e.header.since, None);
    assert!(e.header.since_unbounded.is_empty());
    assert_eq!(ids(&e.resources, "DiagnosticReport"), ["lcr-SYNR00000004"]);
}

#[test]
fn a_forbidden_result_is_skipped_and_the_rest_exported() {
    let server = Server::start();
    let kept = Kept::default();
    server.fail_path("/results/SYNR00000003", 403, false);
    let (rs, t) = export(&server, session(LIVE, FAR, Some(OKTA_LIVE)), &kept, "SYNP000001");
    assert!(t.complete, "{t:?}");
    assert_eq!(
        skips(&t),
        [
            ("lcr-SYNR00000003".into(), "forbidden".into()),
            ("lcr-SYNR00000002".into(), "not_ready".into()),
        ]
    );
    assert_eq!(ids(&rs, "DiagnosticReport"), ["lcr-SYNR00000007", "lcr-SYNR00000001"]);
    // A 403 is no reason to renew.
    assert!(!server.paths().iter().any(|p| p.starts_with("/oauth2")));
}

#[test]
fn a_request_to_wait_ends_the_stream_and_nothing_more_is_asked() {
    let server = Server::start();
    let kept = Kept::default();
    server.fail_path("/results/SYNR00000003", 429, false);
    let (rs, t) = export(&server, session(LIVE, FAR, None), &kept, "SYNP000001");
    assert!(!t.complete);
    let err = t.error.as_ref().unwrap();
    assert_eq!((err.code.as_str(), err.exit_code), ("upstream", Some(5)));
    assert!(ids(&rs, "DiagnosticReport").is_empty());
    let paths = server.paths();
    assert!(paths.last().unwrap().ends_with("/results/SYNR00000003"), "{paths:?}");
    assert!(!paths.iter().any(|p| p.contains("SYNR00000001")));
}

#[test]
fn a_result_naming_nobody_here_is_never_filed_under_the_only_person() {
    let server = Server::start();
    let kept = Kept::default();
    // The account alone: no dependents, and the shared accounts not served.
    server.account("account-alone.json");
    server.fail_path("/protected/patients/current/linkedAccounts", 404, true);
    let e = export_since(&server, session(LIVE, FAR, None), &kept, "SYNP000001", None);
    assert!(e.trailer.complete);
    let mut reports = ids(&e.resources, "DiagnosticReport");
    reports.sort_unstable();
    assert_eq!(reports, ["lcr-SYNR00000001", "lcr-SYNR00000003", "lcr-SYNR00000007"]);
    for r in &e.resources {
        let text = r.to_string();
        for other in [
            "SYNR00000004",
            "SYNR00000005",
            "SYNR00000006",
            "SYNP000002",
            "SYNP000003",
        ] {
            assert!(!text.contains(other), "{other} in {}", r["id"]);
        }
    }
    assert!(!server
        .paths()
        .iter()
        .any(|p| p.contains("SYNR00000004") || p.contains("SYNR00000005")));
    assert_eq!(e.warnings.len(), 2, "{:?}", e.warnings);
    assert!(e.warnings[0].contains("404"), "{}", e.warnings[0]);
    assert!(
        e.warnings[1].starts_with("3 result(s) name a person"),
        "{}",
        e.warnings[1]
    );
}

#[test]
fn a_failed_renewal_ends_the_run_and_okta_is_asked_once() {
    for status in [503, 429] {
        let server = Server::start();
        let kept = Kept::default();
        server.fail_path("/oauth2/default/v1/token", status, true);
        // The household reads with the live token; the token then expires
        // before the results are read.
        let client = Client::new(
            &profile(),
            session("dummy-old-token", 1, Some(OKTA_LIVE)),
            &kept,
            server.endpoints(),
        )
        .unwrap();
        let mut site = Site::new(client, true);
        let e = site.household().err().unwrap();
        assert_eq!(e.exit_code(), 5, "{status}");
        assert!(commands::ends_run(&e), "{status}: {e}");
        // A second read asks Okta nothing more.
        let again = site.headers().err().unwrap();
        assert_eq!(again.message(), e.message());
        let paths = server.paths();
        let okta: Vec<&String> = paths.iter().filter(|p| p.starts_with("/oauth2/")).collect();
        assert_eq!(okta.len(), 2, "{status}: one authorize, one token: {okta:?}");
        assert!(!paths.iter().any(|p| p.starts_with("/protected")), "{paths:?}");
        assert!(kept.0.lock().unwrap().is_empty());
    }
}

#[test]
fn a_renewal_failing_mid_export_ends_it_incomplete() {
    let server = Server::start();
    let kept = Kept::default();
    // Every read after the household and the list is refused, and the
    // renewal that 401 asks for fails at the token endpoint.
    server.fail_after(3, 401);
    server.fail_path("/oauth2/default/v1/token", 503, true);
    let (_, t) = export(&server, session(LIVE, FAR, Some(OKTA_LIVE)), &kept, "SYNP000001");
    assert!(!t.complete);
    assert_eq!(
        t.error.as_ref().unwrap().exit_code,
        Some(5),
        "{:?} {:?}",
        t.error,
        server.paths()
    );
    let paths = server.paths();
    assert_eq!(paths.iter().filter(|p| p.contains("/v1/token")).count(), 1, "{paths:?}");
    assert_eq!(
        paths.iter().filter(|p| p.contains("/results/SYNR")).count(),
        1,
        "{paths:?}"
    );
}

#[test]
fn every_resource_is_dated_by_its_read_and_the_pdf_by_its_listed_date() {
    let server = Server::start();
    let kept = Kept::default();
    let e = export_since(&server, session(LIVE, FAR, None), &kept, "SYNP000001", None);
    let pulled = e.header.pulled_at.as_str();
    for kind in [
        "Organization",
        "Patient",
        "Observation",
        "DiagnosticReport",
        "Binary",
        "DocumentReference",
    ] {
        assert!(!of(&e.resources, kind).is_empty(), "no {kind} exported");
    }
    for r in &e.resources {
        let at = r["meta"]["lastUpdated"]
            .as_str()
            .unwrap_or_else(|| panic!("{} has no lastUpdated", r["id"]));
        if matches!(r["resourceType"].as_str(), Some("Binary" | "DocumentReference")) {
            // The report PDF carries the date Labcorp lists it with.
            assert_eq!(at, "2026-03-05T10:00:00Z", "{}", r["id"]);
            continue;
        }
        // Every read time is RFC 3339 UTC from the same clock, so text
        // order is time order.
        assert!(at.ends_with('Z') && at >= pulled, "{}: {at} before {pulled}", r["id"]);
    }
    for kind in ["Organization", "Patient"] {
        assert_eq!(of(&e.resources, kind)[0]["meta"]["lastUpdated"], pulled);
    }
}

/// The PDF Labcorp serves while a test is still preliminary, then once the
/// report is final: other bytes under the same listed report date.
const PDF_PRELIMINARY: &[u8] = b"%PDF-1.4\n% SYNTHETIC TEST DATA - PRELIMINARY REPORT\n%%EOF\n";
const PDF_FINAL: &[u8] = b"%PDF-1.4\n% SYNTHETIC TEST DATA - FINAL REPORT, ALL TESTS IN\n%%EOF\n";

/// One resource of an export as a store files it: its line, and the
/// provenance of the record filed from it.
fn filed(e: &Exported, id: &str) -> (RawResource, Provenance) {
    let v = e
        .resources
        .iter()
        .find(|r| r["id"] == id)
        .unwrap_or_else(|| panic!("no {id}"));
    let r = RawResource::from_value(v).unwrap();
    let p = Provenance::from_stream(&e.header, &r, "2026-01-01T00:00:00Z", "medrec-test");
    (r, p)
}

/// The same for a resource no record is filed from, as a store keeps a
/// report's `Binary` and `DocumentReference`: with no provenance of its
/// own, decided against one with no known time (DESIGN.md §1.4, v0.6.5).
fn held_bare(e: &Exported, id: &str) -> (RawResource, Provenance) {
    let (r, mut p) = filed(e, id);
    if let Some(s) = p.source_resource.as_mut() {
        s.last_updated = None;
    }
    assert!(p.current_at().is_none(), "{id}");
    (r, p)
}

#[test]
fn the_final_report_replaces_the_preliminary_one_in_the_store() {
    let server = Server::start();
    let kept = Kept::default();
    server.item_status("PRELIMINARY", PDF_PRELIMINARY);
    let early = export_since(&server, session(LIVE, FAR, None), &kept, "SYNP000001", None);
    // A second apart at least: read times are written to the second.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    server.item_status("FINAL", PDF_FINAL);
    let late = export_since(&server, session(LIVE, FAR, None), &kept, "SYNP000001", None);
    // The PDF changed under the same listed date: held with no time of its
    // own, the final one replaces it.
    for id in ["lcb-SYNR00000001", "lcd-SYNR00000001"] {
        let (held, held_p) = held_bare(&early, id);
        let (incoming, incoming_p) = filed(&late, id);
        assert_eq!(
            held.value().unwrap()["meta"]["lastUpdated"],
            incoming.value().unwrap()["meta"]["lastUpdated"]
        );
        assert_eq!(decide(&held, &held_p, &incoming, &incoming_p), Filing::Replaces, "{id}");
        // Held with the provenance of a record filed from it, the final one
        // still replaces it: other content at the same time, by the same
        // route (`meta.source`), read later (v0.6.6's tie rule).
        let (held, held_p) = filed(&early, id);
        assert_eq!(decide(&held, &held_p, &incoming, &incoming_p), Filing::Replaces, "{id}");
        // And the preliminary stream imported again afterwards changes
        // nothing.
        assert_eq!(decide(&incoming, &incoming_p, &held, &held_p), Filing::Older, "{id}");
    }
    // The records, dated by the read: the report changed status and
    // replaces; the value did not change and only refreshes.
    for (id, want) in [
        ("lcr-SYNR00000001", Filing::Replaces),
        ("lco-SYNR00000001-000001-000002", Filing::Refreshed),
    ] {
        let (held, held_p) = filed(&early, id);
        let (incoming, incoming_p) = filed(&late, id);
        assert_eq!(decide(&held, &held_p, &incoming, &incoming_p), want, "{id}");
    }
    // Read again unchanged, the final PDF is the same line: nothing to
    // rewrite.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let again = export_since(&server, session(LIVE, FAR, None), &kept, "SYNP000001", None);
    for id in ["lcb-SYNR00000001", "lcd-SYNR00000001"] {
        assert_eq!(filed(&late, id).0.raw, filed(&again, id).0.raw, "{id}");
    }
}

#[test]
fn a_read_keeps_the_people_it_lists_and_their_labels_reach_the_stream() {
    let server = Server::start();
    let kept = Kept::default();
    let dir = std::env::temp_dir().join(format!("labcorp-e2e-labels-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.json");
    std::fs::write(&path, r#"{"profiles":{"home":{}}}"#).unwrap();
    let store = || {
        pk_cli_config::ConfigStore::new("labcorp")
            .with_override(Some(path.clone()))
            .with_lock_dir(&dir)
    };
    let site = |s| {
        let client = Client::new(&profile(), s, &kept, server.endpoints()).unwrap();
        Site::new(client, true).with_labels(store(), home())
    };
    // The read lists the account, its dependent and the accepted linked
    // account, by patient id alone.
    let people = site(session(LIVE, FAR, None)).household().unwrap();
    assert_eq!(people.len(), 3);
    let raw = std::fs::read_to_string(&path).unwrap();
    let v: Value = serde_json::from_str(&raw).unwrap();
    let members = v["profiles"]["home"]["members"].as_object().unwrap();
    let sam = patient_id("SYNP000002");
    assert_eq!(members.len(), 3, "{raw}");
    assert_eq!(members[&sam]["relationship"], "proxy", "{raw}");
    for leaked in ["SYNP", "Alex", "Sam", "Jordan", "EXAMPLE"] {
        assert!(!raw.contains(leaked), "{leaked} in the config: {raw}");
    }
    // A label set afterwards reaches the stream header's patient.
    let mut v = v;
    v["profiles"]["home"]["members"][&sam]["label"] = "kid".into();
    std::fs::write(&path, v.to_string()).unwrap();
    let mut s = site(session(LIVE, FAR, None));
    let people = s.household().unwrap();
    let p = people.iter().find(|p| p.id == "SYNP000002").unwrap().clone();
    assert_eq!(p.label.as_deref(), Some("kid"));
    let headers = s.headers().unwrap();
    let mut out = Vec::new();
    commands::stream(&mut s, &people, &p, headers, None, true, &mut out).unwrap();
    let mut reader = RecordsReader::new(std::io::Cursor::new(out));
    let header = reader.header().unwrap();
    assert_eq!(header.patient.id, sam);
    assert_eq!(header.patient.label.as_deref(), Some("kid"));
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_config_that_cannot_keep_the_people_does_not_stop_a_read() {
    let server = Server::start();
    let kept = Kept::default();
    let dir = std::env::temp_dir().join(format!("labcorp-e2e-badconfig-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.json");
    // A members entry that does not read as one.
    std::fs::write(&path, r#"{"profiles":{"home":{"members":{"x":5}}}}"#).unwrap();
    let client = Client::new(&profile(), session(LIVE, FAR, None), &kept, server.endpoints()).unwrap();
    let store = pk_cli_config::ConfigStore::new("labcorp")
        .with_override(Some(path.clone()))
        .with_lock_dir(&dir);
    let mut site = Site::new(client, true).with_labels(store, home());
    let people = site.household().unwrap();
    assert_eq!(people.len(), 3);
    assert!(people.iter().all(|p| p.label.is_none()));
    assert_eq!(site.warnings.len(), 1, "{:?}", site.warnings);
    assert!(site.warnings[0].contains("config path"), "{:?}", site.warnings);
    // The config is left as it was.
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        r#"{"profiles":{"home":{"members":{"x":5}}}}"#
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// An API session that ends during a run (about hourly) is opened again
/// each time, as long as a read passed since the last opening.
#[test]
fn an_api_session_is_opened_again_each_time_it_ends() {
    let server = Server::start();
    server.end_api_sessions(1);
    let kept = Kept::default();
    let mut s = session(LIVE, FAR, Some(OKTA_LIVE));
    s.api_cookies = None;
    let mut client = Client::new(&profile(), s, &kept, server.endpoints()).unwrap();
    client.get_json("/protected/patients/current").unwrap();
    server.end_api_sessions(2);
    client.get_json("/protected/patients/current").unwrap();
    server.end_api_sessions(3);
    client.get_json("/protected/patients/current").unwrap();
    let logins = server.seen().iter().filter(|s| s.method == "POST").count();
    assert_eq!(logins, 3);
    assert_eq!(
        kept.0.lock().unwrap().last().unwrap().3.as_deref(),
        Some(api_opened_nth(3).as_str())
    );
}

/// An API login that fails is kept: later reads return it without asking
/// again, and it ends an export's run.
#[test]
fn a_failed_api_login_is_asked_once_and_ends_the_run() {
    let server = Server::start();
    server.fail_path("/protected/patients/current/login", 500, true);
    let kept = Kept::default();
    let mut s = session(LIVE, FAR, Some(OKTA_LIVE));
    s.api_cookies = None;
    let mut client = Client::new(&profile(), s, &kept, server.endpoints()).unwrap();
    let first = client.get_json("/protected/patients/current").err().unwrap();
    let second = client.get_json("/protected/patients/current").err().unwrap();
    assert_eq!(first.exit_code(), 5);
    assert_eq!(first.reason(), Some(labcorp::client::API_LOGIN_FAILED));
    assert_eq!(second.to_string(), first.to_string());
    assert!(commands::ends_run(&first));
    assert_eq!(server.seen().len(), 1, "one login, no read");
    assert!(kept.0.lock().unwrap().is_empty());
}

/// An API login that stays refused: the token is renewed once and the login
/// tried once more, or not again when the run had renewed already. Then it is
/// exit 3 with the sign-in that replaces the session, and a later read returns
/// it without asking again.
#[test]
fn an_api_login_that_stays_refused_is_exit_3_naming_the_sign_in() {
    const LOGIN: &str = "/protected/patients/current/login";
    for (token, expires_at, logins) in [(LIVE, FAR, 2), ("dummy-old-token", 1, 1)] {
        for status in [401, 403] {
            let server = Server::start();
            server.fail_path(LOGIN, status, true);
            let kept = Kept::default();
            let mut s = session(token, expires_at, Some(OKTA_LIVE));
            s.api_cookies = None;
            let mut client = Client::new(&profile(), s, &kept, server.endpoints()).unwrap();
            let first = client.get_json("/protected/patients/current").err().unwrap();
            assert_eq!(first.exit_code(), 3, "{first}");
            assert_eq!(first.reason(), Some(Reason::CredentialRefused));
            assert!(first.message().contains(&status.to_string()), "{first}");
            assert_eq!(
                first.remedy(),
                Some("labcorp auth login --browser --profile home --overwrite")
            );
            assert!(commands::ends_run(&first));
            let seen = server.seen();
            let posts = |path: &str| seen.iter().filter(|s| s.method == "POST" && s.target == path).count();
            assert_eq!(posts(LOGIN), logins, "{token}");
            assert_eq!(posts("/oauth2/default/v1/token"), 1, "{token}");
            // Okta's authorize request beside them, and no read.
            assert_eq!(seen.len(), logins + 2, "{token}");

            let second = client.get_json("/protected/patients/current").err().unwrap();
            assert_eq!(second.to_string(), first.to_string());
            assert_eq!((second.exit_code(), second.reason()), (3, first.reason()));
            assert_eq!(server.seen().len(), seen.len(), "asked again");
        }
    }
}

/// Two runs, each holding the session as it was stored, that find it needs
/// renewing: the second uses what the first stored, and asks Okta and the API
/// for nothing.
#[test]
fn a_session_another_run_renewed_is_used() {
    let server = Server::start();
    let (dir, store) = vault("shared");
    let (who, profiles) = (home(), || Ok(serde_json::from_str(r#"{"home":{}}"#).unwrap()));
    for stale in [
        session("dummy-old-token", 1, Some(OKTA_LIVE)),
        session("dummy-stale-token", FAR, Some(OKTA_LIVE)),
    ] {
        store.put(&who, &stale).unwrap();
        let stored = Stored::new(&store, &who, &profiles);
        let run = || Client::new(who.name(), store.load(&who).unwrap(), &stored, server.endpoints()).unwrap();
        // Renewals at Okta, and logins to the API.
        let asked = || {
            let count = |end: &str| server.paths().iter().filter(|p| p.ends_with(end)).count();
            (count("/v1/token"), count("/protected/patients/current/login"))
        };
        let (mut first, mut second) = (run(), run());
        first.get_json("/protected/patients/current").unwrap();
        let after_first = asked();
        second.get_json("/protected/patients/current").unwrap();
        assert_eq!(asked(), after_first, "the second run asked for something");
        assert_eq!(store.load(&who).unwrap().access_token.expose(), RENEWED);
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// An API session that another run opened, and that has ended too: it is tried,
/// and then the run opens its own.
#[test]
fn a_session_another_run_opened_can_have_ended() {
    let server = Server::start();
    let (dir, store) = vault("ended");
    let (who, profiles) = (home(), || Ok(serde_json::from_str(r#"{"home":{}}"#).unwrap()));
    let with = |cookie: &str| {
        let mut s = session(LIVE, FAR, Some(OKTA_LIVE));
        s.api_cookies = Some(Secret::new(cookie.to_string()));
        s
    };
    let stored = Stored::new(&store, &who, &profiles);
    let mut client = Client::new(who.name(), with(API_ENDED), &stored, server.endpoints()).unwrap();
    store
        .put(&who, &with("patientPortalSessionId=dummy-api-ended-too"))
        .unwrap();
    client.get_json("/protected/patients/current").unwrap();
    let sent: Vec<_> = server
        .seen()
        .iter()
        .map(|s| (s.method.clone(), s.headers.get("cookie").cloned()))
        .collect();
    let get = |cookie: &str| ("GET".to_string(), Some(cookie.to_string()));
    assert_eq!(sent.len(), 4, "{sent:?}");
    assert_eq!(sent[0], get(API_ENDED));
    assert_eq!(sent[1], get("patientPortalSessionId=dummy-api-ended-too"));
    assert_eq!(sent[2].0, "POST");
    assert_eq!(sent[3], get(API_OPENED));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The lock is given up between the API login, the renewal and the login again:
/// together they can take longer than another run waits.
#[test]
fn the_lock_is_given_up_between_a_login_and_a_renewal() {
    /// What was asked while each hold of the lock lasted.
    struct Holds<'a>(&'a Server, Mutex<Vec<usize>>);
    impl Keep for Holds<'_> {
        fn alone(&self, renew: &mut dyn FnMut() -> Result<(), CliError>) -> Result<(), CliError> {
            let before = self.0.seen().len();
            let done = renew();
            self.1.lock().unwrap().push(self.0.seen().len() - before);
            done
        }
        fn keep(&self, _: &Session) -> Result<(), CliError> {
            Ok(())
        }
    }
    let server = Server::start();
    let holds = Holds(&server, Mutex::default());
    let stale = session("dummy-stale-token", FAR, Some(OKTA_LIVE));
    let mut client = Client::new(&profile(), stale, &holds, server.endpoints()).unwrap();
    client.get_json("/protected/patients/current").unwrap();
    // The login, Okta's two requests, the login again.
    assert_eq!(*holds.1.lock().unwrap(), [1, 2, 1]);
}

/// The profile is signed in to another account while a run goes on: the run
/// stays with the account it started with, and leaves the new sign-in as it
/// is. Its own token is renewed, or its API session opened again.
#[test]
fn a_run_stays_with_the_sign_in_it_started_with() {
    let server = Server::start();
    let (dir, store) = vault("swap");
    let (who, profiles) = (home(), || Ok(serde_json::from_str(r#"{"home":{}}"#).unwrap()));
    for held in [
        session("dummy-old-token", 1, Some(OKTA_LIVE)),
        session("dummy-stale-token", FAR, Some(OKTA_LIVE)),
    ] {
        store.put(&who, &held).unwrap();
        let stored = Stored::new(&store, &who, &profiles);
        let mut client = Client::new(who.name(), held, &stored, server.endpoints()).unwrap();
        let mut other = session("dummy-other-account", FAR, Some("idx=dummy-okta-other"));
        other.captured_at = "2026-01-01T00:10:00Z".into();
        store.put(&who, &other).unwrap();
        let before = server.seen().len();
        client.get_json("/protected/patients/current").unwrap();
        for s in &server.seen()[before..] {
            let sent = format!("{:?}", s.headers);
            assert!(!sent.contains("other"), "{sent}");
        }
        let kept = store.load(&who).unwrap();
        assert_eq!(kept.access_token.expose(), "dummy-other-account");
        assert_eq!(kept.renewed_at, None);
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A renewal of a profile that was removed meanwhile stores nothing: gone
/// before it, nothing is sent; gone while it runs, also with the name added
/// again, the session is dropped.
#[test]
fn a_renewal_stores_nothing_for_a_removed_profile() {
    let server = Server::start();
    let (dir, store) = vault("gone");
    let who = home();
    let stale = || session("dummy-old-token", 1, Some(OKTA_LIVE));
    let mut again = Profiles::new();
    again.add(profile());
    for now in [Profiles::new(), again] {
        store.put(&who, &stale()).unwrap();
        // As a removal does it: the session goes, then the config entry.
        let profiles = || {
            store.delete(&who).unwrap();
            Ok(now.clone())
        };
        let stored = Stored::new(&store, &who, &profiles);
        let mut client = Client::new(who.name(), stale(), &stored, server.endpoints()).unwrap();
        assert!(client.get_json("/protected/patients/current").is_err());
        assert!(store.get(&who).unwrap().is_none());
    }
    let (sent, unread) = (server.seen().len(), || panic!("the config was read"));
    let stored = Stored::new(&store, &who, &unread);
    let mut client = Client::new(who.name(), stale(), &stored, server.endpoints()).unwrap();
    let e = client.get_json("/protected/patients/current").unwrap_err();
    assert_eq!((e.exit_code(), server.seen().len()), (3, sent));
    std::fs::remove_dir_all(&dir).unwrap();
}

fn vault(tag: &str) -> (std::path::PathBuf, SessionStore) {
    let dir = std::env::temp_dir().join(format!("labcorp-e2e-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = SessionStore::with_vault(Vault::new(MemoryKeys::new(), dir.join("vault")));
    (dir, store)
}

/// What v0.2.2 wrote (`fixtures/written-by-v0.2.2.json`) is read with no
/// sign-in and no new key: the session, a person's label and the browser
/// profile. A rename moves none of it, and the config keeps the shape v0.2.2
/// reads until then.
#[test]
fn what_v0_2_2_stored_works_without_a_new_sign_in() {
    let server = Server::start();
    let dir = std::env::temp_dir().join(format!("labcorp-e2e-upgrade-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("vault")).unwrap();
    let old: Value = serde_json::from_str(include_str!("fixtures/written-by-v0.2.2.json")).unwrap();
    let path = dir.join("config.json");
    std::fs::write(&path, old["config"].to_string()).unwrap();
    for (file, sealed) in old["vault"].as_object().unwrap() {
        let bytes = STANDARD.decode(sealed.as_str().unwrap()).unwrap();
        std::fs::write(dir.join("vault").join(file), bytes).unwrap();
    }
    let keys = std::sync::Arc::new(MemoryKeys::new());
    let key = Secret::new(old["vault_key"].as_str().unwrap().to_string());
    keys.set("vault-key", &key).unwrap();
    // v0.2.2 kept Chrome's profile here, by the profile's name.
    std::fs::create_dir_all(dir.join("piekstra.labcorp/browser-profile-adult1")).unwrap();
    let sessions = SessionStore::with_vault(Vault::new(keys.clone(), dir.join("vault")));
    let config = || {
        let store = pk_cli_config::ConfigStore::new("labcorp").with_override(Some(path.clone()));
        store.with_lock_dir(&dir)
    };
    let name = |n: &str| ProfileName::parse(n).unwrap();
    let profiles = || Ok(config().load::<Config>().unwrap().profiles);
    let stored = |n: &str| profiles().unwrap().stored(&name(n)).unwrap();
    let files = || {
        let all = std::fs::read_dir(dir.join("vault")).unwrap();
        let mut all: Vec<String> = all.map(|f| f.unwrap().file_name().into_string().unwrap()).collect();
        all.retain(|f| !f.starts_with('.'));
        all.sort();
        all
    };
    let before = files();
    assert_eq!(before.len(), 2);
    let sam = |who: &StoredProfile| {
        let kept = Stored::new(&sessions, who, &profiles);
        let session = sessions.load(who).unwrap();
        let client = Client::new(who.name(), session, &kept, server.endpoints()).unwrap();
        let mut site = Site::new(client, true).with_labels(config(), who.clone());
        let people = site.household().unwrap();
        people.into_iter().find(|p| p.id == "SYNP000002").unwrap().label
    };

    let adult1 = stored("adult1");
    assert_eq!(sam(&adult1).as_deref(), Some("kid1"));
    let raw = || std::fs::read_to_string(&path).unwrap();
    assert!(
        !raw().contains(NEWER_KEY) && !raw().contains("storage_name"),
        "{}",
        raw()
    );

    let renamed = config().update(|c: &mut Config| c.profiles.rename(&name("adult1"), &name("home")));
    renamed.unwrap();
    let home = stored("home");
    assert_eq!(sam(&home).as_deref(), Some("kid1"));
    for who in [&adult1, &home] {
        assert!(pk_cli_browser::named_profile_exists_in(&dir, "labcorp", who.storage()).unwrap());
    }
    assert_eq!(files(), before);
    assert_eq!(keys.writes(), 1, "the key stays the one v0.2.2 made");
    assert!(raw().contains(NEWER_KEY));
    std::fs::remove_dir_all(&dir).unwrap();
}
