//! Identity end to end over the socket: owner bootstrap, AI principals and tokens, the role
//! matrix, human-only operations, revocation, and the tamper-evident audit log.

#![allow(clippy::unwrap_used)] // Test helpers: a failed unwrap is a test failure.

use fta_core::Nanos;
use fta_rpc::api::v1 as pb;
use fta_rpc::api::v1::audit_service_client::AuditServiceClient;
use fta_rpc::api::v1::principal_service_client::PrincipalServiceClient;
use fta_rpc::api::v1::server_service_client::ServerServiceClient;
use fta_rpc::auth::Bearer;
use fta_rpc::tonic::Code;
use fta_rpc::tonic::service::interceptor::InterceptedService;
use fta_rpc::tonic::transport::Channel;
use fta_server::config::Config;
use fta_server::daemon;
use fta_spi::ports::KvStore;
use fta_testkit::{ManualClock, MemKvStore};
use std::path::Path;
use std::sync::Arc;

type Ch = InterceptedService<Channel, Bearer>;

struct Clients {
    server: ServerServiceClient<Ch>,
    principals: PrincipalServiceClient<Ch>,
    audit: AuditServiceClient<Ch>,
}

async fn clients(socket: &Path, token: Option<&str>) -> Clients {
    let ch = fta_rpc::uds::connect(socket).await.unwrap();
    let b = Bearer::new(token).unwrap();
    Clients {
        server: ServerServiceClient::with_interceptor(ch.clone(), b.clone()),
        principals: PrincipalServiceClient::with_interceptor(ch.clone(), b.clone()),
        audit: AuditServiceClient::with_interceptor(ch, b),
    }
}

fn config(root: &Path) -> Config {
    Config {
        instance: "test".into(),
        data_dir: root.join("data"),
        socket_path: root.join("ftad.sock"),
        owner: "alice".into(),
        vault_kdf: fta_engine::vault::Kdf {
            m_kib: 64,
            t: 1,
            p: 1,
        },
        listen: None,
        metrics: None,
        sandbox: fta_server::sandbox::Policy::BestEffort,
    }
}

fn run<F: std::future::Future<Output = ()> + Send + 'static>(f: F) {
    fta_server::runtime::run(f).unwrap();
}

fn add_req(
    name: &str,
    kind: pb::PrincipalKind,
    roles: &[&str],
    owner: &str,
) -> pb::AddPrincipalRequest {
    pb::AddPrincipalRequest {
        name: name.into(),
        kind: kind as i32,
        roles: roles.iter().map(|r| (*r).to_owned()).collect(),
        owner: owner.into(),
    }
}

#[test]
fn owner_ai_principals_roles_and_audit() {
    run(async {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = config(tmp.path());
        let kv = Arc::new(MemKvStore::default());
        let clock = Arc::new(ManualClock::new(Nanos::from_secs(1_800_000_000).unwrap()));
        let running = daemon::start_with(cfg.clone(), clock, kv.clone())
            .await
            .unwrap();

        // The local owner is a human admin, identified by the socket peer.
        let mut owner = clients(&cfg.socket_path, None).await;
        let me = owner
            .principals
            .who_am_i(pb::WhoAmIRequest {})
            .await
            .unwrap()
            .into_inner();
        let p = me.principal.unwrap();
        assert_eq!(
            (p.name.as_str(), p.roles, me.authenticated_by.as_str()),
            ("alice", vec!["admin".to_owned()], "local-owner")
        );

        // Validation: AI admins, orphan AIs and AIs owned by AIs are rejected.
        for (req, code) in [
            (
                add_req("bot", pb::PrincipalKind::Ai, &["admin"], "alice"),
                Code::InvalidArgument,
            ),
            (
                add_req("bot", pb::PrincipalKind::Ai, &["developer"], ""),
                Code::InvalidArgument,
            ),
            (
                add_req("bot", pb::PrincipalKind::Ai, &["developer"], "nobody"),
                Code::InvalidArgument,
            ),
            (
                add_req("Bad Name", pb::PrincipalKind::Human, &["viewer"], ""),
                Code::InvalidArgument,
            ),
            (
                add_req("bot", pb::PrincipalKind::Ai, &["wizard"], "alice"),
                Code::InvalidArgument,
            ),
        ] {
            let err = owner.principals.add(req).await.unwrap_err();
            assert_eq!(err.code(), code, "{err:?}");
        }

        // A valid AI principal gets a token, shown once.
        let added = owner
            .principals
            .add(add_req(
                "research-bot",
                pb::PrincipalKind::Ai,
                &["developer"],
                "alice",
            ))
            .await
            .unwrap()
            .into_inner();
        let token = added.token;
        assert!(token.starts_with("fta_") && token.len() == 68, "{token}");
        let dup = owner
            .principals
            .add(add_req(
                "research-bot",
                pb::PrincipalKind::Ai,
                &["developer"],
                "alice",
            ))
            .await
            .unwrap_err();
        assert_eq!(dup.code(), Code::AlreadyExists);

        // Acting as the AI principal.
        let mut bot = clients(&cfg.socket_path, Some(&token)).await;
        let me = bot
            .principals
            .who_am_i(pb::WhoAmIRequest {})
            .await
            .unwrap()
            .into_inner();
        assert_eq!(me.principal.unwrap().name, "research-bot");
        assert_eq!(me.authenticated_by, "token");
        bot.server.status(pb::StatusRequest {}).await.unwrap();
        // Human-only: denied whatever the roles (invariant 9).
        let denied = bot
            .principals
            .add(add_req("other", pb::PrincipalKind::Human, &["viewer"], ""))
            .await
            .unwrap_err();
        assert_eq!(denied.code(), Code::PermissionDenied);
        assert!(
            denied.message().contains("human-only"),
            "{}",
            denied.message()
        );
        // Missing role: developers can't read the audit log or stop the server.
        assert_eq!(
            bot.audit
                .list(pb::ListAuditRequest::default())
                .await
                .unwrap_err()
                .code(),
            Code::PermissionDenied
        );
        assert_eq!(
            bot.server
                .shutdown(pb::ShutdownRequest::default())
                .await
                .unwrap_err()
                .code(),
            Code::PermissionDenied
        );

        // Unknown tokens are rejected.
        let mut stranger = clients(&cfg.socket_path, Some("fta_not-a-real-token")).await;
        assert_eq!(
            stranger
                .server
                .status(pb::StatusRequest {})
                .await
                .unwrap_err()
                .code(),
            Code::Unauthenticated
        );

        // Removal rules: not the owner, not a human who still owns AIs; removal revokes tokens.
        assert_eq!(
            owner
                .principals
                .remove(pb::RemovePrincipalRequest {
                    name: "alice".into()
                })
                .await
                .unwrap_err()
                .code(),
            Code::FailedPrecondition
        );
        owner
            .principals
            .remove(pb::RemovePrincipalRequest {
                name: "research-bot".into(),
            })
            .await
            .unwrap();
        assert_eq!(
            bot.server
                .status(pb::StatusRequest {})
                .await
                .unwrap_err()
                .code(),
            Code::Unauthenticated
        );
        let names: Vec<String> = owner
            .principals
            .list(pb::ListPrincipalsRequest {})
            .await
            .unwrap()
            .into_inner()
            .principals
            .into_iter()
            .map(|p| p.name)
            .collect();
        assert_eq!(names, vec!["alice"]);

        // The audit log records allowed and denied calls, newest first, and verifies.
        let log = owner
            .audit
            .list(pb::ListAuditRequest {
                limit: 1000,
                before_seq: 0,
            })
            .await
            .unwrap()
            .into_inner()
            .entries;
        assert!(log.windows(2).all(|w| w[0].seq > w[1].seq), "newest first");
        assert_eq!(log.last().unwrap().op, "server.start");
        let denied: Vec<_> = log
            .iter()
            .filter(|e| e.outcome == pb::AuditOutcome::Denied as i32)
            .collect();
        assert!(
            denied
                .iter()
                .any(|e| e.principal == "research-bot" && e.op == "principal.add"),
            "{denied:?}"
        );
        assert!(
            denied
                .iter()
                .any(|e| e.principal == "?" && e.detail.contains("unknown or revoked token"))
        );
        let v = owner
            .audit
            .verify(pb::VerifyAuditRequest {})
            .await
            .unwrap()
            .into_inner();
        assert!(v.ok, "{v:?}");

        // Tampering with a stored entry is detected...
        let key = b"audit/00000000000000000002";
        let mut entry: serde_json::Value =
            serde_json::from_slice(&kv.get(key).await.unwrap().unwrap()).unwrap();
        entry["detail"] = "rewritten".into();
        kv.put(key, &serde_json::to_vec(&entry).unwrap())
            .await
            .unwrap();
        let v = owner
            .audit
            .verify(pb::VerifyAuditRequest {})
            .await
            .unwrap()
            .into_inner();
        assert!(!v.ok);
        assert_eq!(v.first_bad_seq, 2);
        assert!(v.reason.contains("modified"), "{}", v.reason);

        running.shutdown();
        running.wait().await.unwrap();

        // ...and the server refuses to start on a broken log.
        let clock = Arc::new(ManualClock::new(Nanos::from_secs(1_800_000_100).unwrap()));
        let err = daemon::start_with(cfg, clock, kv)
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("audit log is broken"), "{err}");
    });
}

#[test]
fn principals_and_audit_persist_across_restarts_on_surrealkv() {
    run(async {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = config(tmp.path());

        let first = daemon::start(cfg.clone()).await.unwrap();
        let mut c = clients(&cfg.socket_path, None).await;
        let token = c
            .principals
            .add(add_req("bot", pb::PrincipalKind::Ai, &["viewer"], "alice"))
            .await
            .unwrap()
            .into_inner()
            .token;
        first.shutdown();
        first.wait().await.unwrap();

        let second = daemon::start(cfg.clone()).await.unwrap();
        let mut c = clients(&cfg.socket_path, None).await;
        let names: Vec<String> = c
            .principals
            .list(pb::ListPrincipalsRequest {})
            .await
            .unwrap()
            .into_inner()
            .principals
            .into_iter()
            .map(|p| p.name)
            .collect();
        assert_eq!(names, vec!["alice", "bot"]);
        let mut bot = clients(&cfg.socket_path, Some(&token)).await;
        assert_eq!(
            bot.principals
                .who_am_i(pb::WhoAmIRequest {})
                .await
                .unwrap()
                .into_inner()
                .principal
                .unwrap()
                .name,
            "bot"
        );
        let v = c
            .audit
            .verify(pb::VerifyAuditRequest {})
            .await
            .unwrap()
            .into_inner();
        assert!(v.ok, "{v:?}");
        let starts = c
            .audit
            .list(pb::ListAuditRequest {
                limit: 1000,
                before_seq: 0,
            })
            .await
            .unwrap()
            .into_inner()
            .entries
            .into_iter()
            .filter(|e| e.op == "server.start")
            .count();
        assert_eq!(starts, 2, "the chain continues across restarts");
        second.shutdown();
        second.wait().await.unwrap();
    });
}
