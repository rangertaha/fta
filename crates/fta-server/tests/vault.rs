//! The secrets vault end to end: seals, versioned secrets, ciphertext-only storage, AI
//! restrictions, audit without values, tamper detection.

#![allow(clippy::unwrap_used)] // Test helpers: a failed unwrap is a test failure.

use fta_core::Nanos;
use fta_rpc::api::v1 as pb;
use fta_rpc::api::v1::audit_service_client::AuditServiceClient;
use fta_rpc::api::v1::principal_service_client::PrincipalServiceClient;
use fta_rpc::api::v1::secret_service_client::SecretServiceClient;
use fta_rpc::api::v1::vault_service_client::VaultServiceClient;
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

const VALUE: &[u8] = b"cb-api-secret-7f3a9c";

struct C {
    vault: VaultServiceClient<Ch>,
    secrets: SecretServiceClient<Ch>,
    principals: PrincipalServiceClient<Ch>,
    audit: AuditServiceClient<Ch>,
}

async fn clients(socket: &Path, token: Option<&str>) -> C {
    let ch = fta_rpc::uds::connect(socket).await.unwrap();
    let b = Bearer::new(token).unwrap();
    C {
        vault: VaultServiceClient::with_interceptor(ch.clone(), b.clone()),
        secrets: SecretServiceClient::with_interceptor(ch.clone(), b.clone()),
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

fn clock() -> Arc<ManualClock> {
    Arc::new(ManualClock::new(Nanos::from_secs(1_800_000_000).unwrap()))
}

fn put(path: &str, value: &[u8]) -> pb::PutSecretRequest {
    pb::PutSecretRequest {
        path: path.into(),
        value: value.to_vec(),
    }
}

fn get(path: &str, version: u32) -> pb::GetSecretRequest {
    pb::GetSecretRequest {
        path: path.into(),
        version,
    }
}

fn share(s: &str) -> pb::VaultUnsealRequest {
    pb::VaultUnsealRequest {
        key: Some(pb::vault_unseal_request::Key::Share(s.into())),
    }
}

async fn init_shamir(c: &mut C, n: u32, k: u32) -> Vec<String> {
    let r = c
        .vault
        .init(pb::VaultInitRequest {
            seal: Some(pb::vault_init_request::Seal::Shamir(pb::ShamirSeal {
                shares: n,
                threshold: k,
            })),
        })
        .await
        .unwrap()
        .into_inner();
    assert!(!r.status.unwrap().sealed, "init leaves the vault unsealed");
    r.shares
}

/// Every stored value, as raw bytes, for scanning.
async fn all_stored_bytes(kv: &MemKvStore) -> Vec<u8> {
    let mut out = Vec::new();
    for (k, v) in kv.scan_prefix(b"").await.unwrap() {
        out.extend_from_slice(&k);
        out.extend_from_slice(&v);
    }
    out
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

#[test]
fn shamir_vault_lifecycle() {
    run(async {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = config(tmp.path());
        let kv = Arc::new(MemKvStore::default());
        let running = daemon::start_with(cfg.clone(), clock(), kv.clone())
            .await
            .unwrap();
        let mut c = clients(&cfg.socket_path, None).await;

        let st = c
            .vault
            .status(pb::VaultStatusRequest {})
            .await
            .unwrap()
            .into_inner();
        assert!(!st.initialized && st.sealed);
        assert_eq!(
            c.secrets
                .put(put("broker/coinbase/main", VALUE))
                .await
                .unwrap_err()
                .code(),
            Code::FailedPrecondition
        );

        let shares = init_shamir(&mut c, 5, 3).await;
        assert_eq!(shares.len(), 5);
        assert!(shares.iter().all(|s| s.starts_with("fta-share-")));
        assert_eq!(
            c.vault
                .init(pb::VaultInitRequest {
                    seal: Some(pb::vault_init_request::Seal::Shamir(pb::ShamirSeal {
                        shares: 3,
                        threshold: 2
                    }))
                })
                .await
                .unwrap_err()
                .code(),
            Code::AlreadyExists
        );

        // Versioned secrets.
        assert_eq!(
            c.secrets
                .put(put("broker/coinbase/main", b"old"))
                .await
                .unwrap()
                .into_inner()
                .version,
            1
        );
        assert_eq!(
            c.secrets
                .put(put("broker/coinbase/main", VALUE))
                .await
                .unwrap()
                .into_inner()
                .version,
            2
        );
        let cur = c
            .secrets
            .get(get("broker/coinbase/main", 0))
            .await
            .unwrap()
            .into_inner();
        assert_eq!((cur.value.as_slice(), cur.version), (VALUE, 2));
        assert_eq!(
            c.secrets
                .get(get("broker/coinbase/main", 1))
                .await
                .unwrap()
                .into_inner()
                .value,
            b"old"
        );
        assert_eq!(
            c.secrets
                .get(get("broker/coinbase/main", 9))
                .await
                .unwrap_err()
                .code(),
            Code::NotFound
        );
        let hist = c
            .secrets
            .history(pb::SecretHistoryRequest {
                path: "broker/coinbase/main".into(),
            })
            .await
            .unwrap()
            .into_inner()
            .versions;
        assert_eq!(
            hist.iter().map(|v| v.version).collect::<Vec<_>>(),
            vec![1, 2]
        );
        let list = c
            .secrets
            .list(pb::ListSecretsRequest {
                prefix: "broker/".into(),
            })
            .await
            .unwrap()
            .into_inner()
            .secrets;
        assert_eq!(
            (
                list.len(),
                list[0].current_version,
                list[0].updated_by.as_str()
            ),
            (1, 2, "alice")
        );

        // Input validation.
        assert_eq!(
            c.secrets
                .put(put("Broker/../x", VALUE))
                .await
                .unwrap_err()
                .code(),
            Code::InvalidArgument
        );
        assert_eq!(
            c.secrets
                .put(put("broker/x", b""))
                .await
                .unwrap_err()
                .code(),
            Code::InvalidArgument
        );

        // Invariant 11: only ciphertext is stored, and the audit log never holds values.
        let stored = all_stored_bytes(&kv).await;
        assert!(
            !contains(&stored, VALUE),
            "plaintext value found in the store"
        );
        assert!(
            !contains(
                &stored,
                fta_engine::vault::hexbytes::encode(VALUE).as_bytes()
            ),
            "hex-encoded value found in the store"
        );
        let log = c
            .audit
            .list(pb::ListAuditRequest {
                limit: 1000,
                before_seq: 0,
            })
            .await
            .unwrap()
            .into_inner()
            .entries;
        assert!(
            log.iter()
                .any(|e| e.op == "secret.put" && e.detail == "broker/coinbase/main v2")
        );
        assert!(log.iter().all(|e| !e.detail.contains("cb-api-secret")));

        // AI principals never touch values, whatever their roles.
        let token = c
            .principals
            .add(pb::AddPrincipalRequest {
                name: "bot".into(),
                kind: pb::PrincipalKind::Ai as i32,
                roles: vec!["operator".into(), "developer".into()],
                owner: "alice".into(),
            })
            .await
            .unwrap()
            .into_inner()
            .token;
        let mut bot = clients(&cfg.socket_path, Some(&token)).await;
        assert_eq!(
            bot.secrets
                .list(pb::ListSecretsRequest::default())
                .await
                .unwrap()
                .into_inner()
                .secrets
                .len(),
            1,
            "operators may list metadata"
        );
        for code in [
            bot.secrets
                .get(get("broker/coinbase/main", 0))
                .await
                .unwrap_err()
                .code(),
            bot.secrets
                .put(put("broker/coinbase/main", b"x"))
                .await
                .unwrap_err()
                .code(),
            bot.secrets
                .remove(pb::RemoveSecretRequest {
                    path: "broker/coinbase/main".into(),
                })
                .await
                .unwrap_err()
                .code(),
            bot.vault
                .unseal(share(&shares[0]))
                .await
                .unwrap_err()
                .code(),
        ] {
            assert_eq!(code, Code::PermissionDenied);
        }

        // Seal, then unseal with shares: a typo, duplicates and below-threshold don't unseal.
        let st = bot
            .vault
            .seal(pb::VaultSealRequest {})
            .await
            .unwrap()
            .into_inner();
        assert!(st.sealed, "operators (even AI) may seal: it only restricts");
        assert_eq!(
            c.secrets
                .get(get("broker/coinbase/main", 0))
                .await
                .unwrap_err()
                .code(),
            Code::FailedPrecondition
        );
        let mut typo = shares[0].clone();
        typo.pop();
        typo.push(if shares[0].ends_with('0') { '1' } else { '0' });
        assert_eq!(
            c.vault.unseal(share(&typo)).await.unwrap_err().code(),
            Code::InvalidArgument
        );
        assert_eq!(
            c.vault
                .unseal(share(&shares[3]))
                .await
                .unwrap()
                .into_inner()
                .shares_provided,
            1
        );
        assert_eq!(
            c.vault.unseal(share(&shares[3])).await.unwrap_err().code(),
            Code::AlreadyExists
        );
        let st = c
            .vault
            .unseal(share(&shares[1]))
            .await
            .unwrap()
            .into_inner();
        assert!(st.sealed && st.shares_provided == 2);
        let st = c
            .vault
            .unseal(share(&shares[4]))
            .await
            .unwrap()
            .into_inner();
        assert!(!st.sealed, "3 of 5 shares unseal");
        assert_eq!(
            c.secrets
                .get(get("broker/coinbase/main", 0))
                .await
                .unwrap()
                .into_inner()
                .value,
            VALUE
        );

        // Tampered ciphertext is detected, never returned.
        let key = b"vault/secret/broker/coinbase/main";
        let mut rec: serde_json::Value =
            serde_json::from_slice(&kv.get(key).await.unwrap().unwrap()).unwrap();
        let ct = rec["versions"][1]["ciphertext"]
            .as_str()
            .unwrap()
            .to_owned();
        let flipped = format!(
            "{}{}",
            &ct[..ct.len() - 1],
            if ct.ends_with('0') { '1' } else { '0' }
        );
        rec["versions"][1]["ciphertext"] = flipped.into();
        kv.put(key, &serde_json::to_vec(&rec).unwrap())
            .await
            .unwrap();
        assert_eq!(
            c.secrets
                .get(get("broker/coinbase/main", 2))
                .await
                .unwrap_err()
                .code(),
            Code::DataLoss
        );
        assert_eq!(
            c.secrets
                .get(get("broker/coinbase/main", 1))
                .await
                .unwrap()
                .into_inner()
                .value,
            b"old",
            "other versions unaffected"
        );

        assert_eq!(
            c.secrets
                .remove(pb::RemoveSecretRequest {
                    path: "broker/coinbase/main".into()
                })
                .await
                .unwrap()
                .into_inner()
                .versions_destroyed,
            2
        );
        assert_eq!(
            c.secrets
                .get(get("broker/coinbase/main", 0))
                .await
                .unwrap_err()
                .code(),
            Code::NotFound
        );

        running.shutdown();
        running.wait().await.unwrap();

        // A restart comes up sealed; shares from another vault (valid checksums) don't unseal it.
        let running = daemon::start_with(cfg.clone(), clock(), kv.clone())
            .await
            .unwrap();
        let mut c = clients(&cfg.socket_path, None).await;
        c.secrets
            .list(pb::ListSecretsRequest::default())
            .await
            .unwrap();
        let st = c
            .vault
            .status(pb::VaultStatusRequest {})
            .await
            .unwrap()
            .into_inner();
        assert!(st.initialized && st.sealed, "always starts sealed");
        let other = {
            let tmp2 = tempfile::tempdir().unwrap();
            let cfg2 = config(tmp2.path());
            let r2 = daemon::start_with(cfg2.clone(), clock(), Arc::new(MemKvStore::default()))
                .await
                .unwrap();
            let mut c2 = clients(&cfg2.socket_path, None).await;
            let s = init_shamir(&mut c2, 5, 3).await;
            r2.shutdown();
            r2.wait().await.unwrap();
            s
        };
        c.vault.unseal(share(&shares[0])).await.unwrap();
        c.vault.unseal(share(&shares[2])).await.unwrap();
        let err = c.vault.unseal(share(&other[4])).await.unwrap_err();
        assert_eq!(err.code(), Code::PermissionDenied, "{err:?}");
        assert_eq!(
            c.vault
                .status(pb::VaultStatusRequest {})
                .await
                .unwrap()
                .into_inner()
                .shares_provided,
            0,
            "a failed attempt starts over"
        );
        for s in [&shares[0], &shares[2], &shares[1]] {
            c.vault.unseal(share(s)).await.unwrap();
        }
        assert!(
            !c.vault
                .status(pb::VaultStatusRequest {})
                .await
                .unwrap()
                .into_inner()
                .sealed
        );
        running.shutdown();
        running.wait().await.unwrap();
    });
}

#[test]
fn passphrase_vault() {
    run(async {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = config(tmp.path());
        let running = daemon::start_with(cfg.clone(), clock(), Arc::new(MemKvStore::default()))
            .await
            .unwrap();
        let mut c = clients(&cfg.socket_path, None).await;
        let init = |p: &str| pb::VaultInitRequest {
            seal: Some(pb::vault_init_request::Seal::Passphrase(
                pb::PassphraseSeal {
                    passphrase: p.into(),
                },
            )),
        };
        assert_eq!(
            c.vault.init(init("short")).await.unwrap_err().code(),
            Code::InvalidArgument
        );
        let r = c
            .vault
            .init(init("correct horse battery"))
            .await
            .unwrap()
            .into_inner();
        assert!(r.shares.is_empty());
        c.secrets
            .put(put("provider/coinbase", VALUE))
            .await
            .unwrap();
        c.vault.seal(pb::VaultSealRequest {}).await.unwrap();
        let pp = |p: &str| pb::VaultUnsealRequest {
            key: Some(pb::vault_unseal_request::Key::Passphrase(p.into())),
        };
        assert_eq!(
            c.vault
                .unseal(pp("wrong passphrase!"))
                .await
                .unwrap_err()
                .code(),
            Code::PermissionDenied
        );
        assert_eq!(
            c.vault
                .unseal(share("fta-share-00"))
                .await
                .unwrap_err()
                .code(),
            Code::InvalidArgument
        );
        assert!(
            !c.vault
                .unseal(pp("correct horse battery"))
                .await
                .unwrap()
                .into_inner()
                .sealed
        );
        assert_eq!(
            c.secrets
                .get(get("provider/coinbase", 0))
                .await
                .unwrap()
                .into_inner()
                .value,
            VALUE
        );
        running.shutdown();
        running.wait().await.unwrap();
    });
}
