//! Second-factor (TOTP) step-up for human-only operations.

#![allow(clippy::unwrap_used)] // Test helpers: a failed unwrap is a test failure.

use fta_core::{DurationNs, Nanos};
use fta_engine::totp;
use fta_rpc::api::v1 as pb;
use fta_rpc::api::v1::auth_service_client::AuthServiceClient;
use fta_rpc::api::v1::principal_service_client::PrincipalServiceClient;
use fta_rpc::api::v1::secret_service_client::SecretServiceClient;
use fta_rpc::api::v1::vault_service_client::VaultServiceClient;
use fta_rpc::auth::Bearer;
use fta_rpc::tonic::Code;
use fta_rpc::tonic::service::interceptor::InterceptedService;
use fta_rpc::tonic::transport::Channel;
use fta_server::config::Config;
use fta_server::daemon;
use fta_spi::ports::Clock;
use fta_testkit::{ManualClock, MemKvStore};
use std::path::Path;
use std::sync::Arc;

type Ch = InterceptedService<Channel, Bearer>;

struct C {
    bearer: Bearer,
    auth: AuthServiceClient<Ch>,
    vault: VaultServiceClient<Ch>,
    secrets: SecretServiceClient<Ch>,
    principals: PrincipalServiceClient<Ch>,
}

async fn clients(socket: &Path) -> C {
    let ch = fta_rpc::uds::connect(socket).await.unwrap();
    let b = Bearer::new(None).unwrap();
    C {
        bearer: b.clone(),
        auth: AuthServiceClient::with_interceptor(ch.clone(), b.clone()),
        vault: VaultServiceClient::with_interceptor(ch.clone(), b.clone()),
        secrets: SecretServiceClient::with_interceptor(ch.clone(), b.clone()),
        principals: PrincipalServiceClient::with_interceptor(ch, b),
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

fn code(secret: &[u8], clock: &ManualClock) -> String {
    format!("{:06}", totp::code_at(secret, totp::step(clock.now())))
}

fn put(path: &str) -> pb::PutSecretRequest {
    pb::PutSecretRequest {
        path: path.into(),
        value: b"v".to_vec(),
    }
}

fn share(s: &str) -> pb::VaultUnsealRequest {
    pb::VaultUnsealRequest {
        key: Some(pb::vault_unseal_request::Key::Share(s.into())),
    }
}

#[test]
fn step_up_lifecycle() {
    run(async {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = config(tmp.path());
        let kv = Arc::new(MemKvStore::default());
        let clock = Arc::new(ManualClock::new(Nanos::from_secs(1_800_000_000).unwrap()));
        let running = daemon::start_with(cfg.clone(), clock.clone(), kv.clone())
            .await
            .unwrap();
        let mut c = clients(&cfg.socket_path).await;

        let shares = c
            .vault
            .init(pb::VaultInitRequest {
                seal: Some(pb::vault_init_request::Seal::Shamir(pb::ShamirSeal {
                    shares: 3,
                    threshold: 2,
                })),
            })
            .await
            .unwrap()
            .into_inner()
            .shares;

        // Before enrollment, human-only operations need no code.
        c.secrets.put(put("broker/a")).await.unwrap();

        // First enrollment needs the unseal credentials: nothing, or one share (below threshold), is refused.
        assert_eq!(
            c.auth
                .totp_enroll(pb::TotpEnrollRequest::default())
                .await
                .unwrap_err()
                .code(),
            Code::PermissionDenied
        );
        let one = pb::TotpEnrollRequest {
            shares: vec![shares[0].clone()],
            passphrase: String::new(),
        };
        assert_eq!(
            c.auth.totp_enroll(one).await.unwrap_err().code(),
            Code::PermissionDenied
        );
        let two = pb::TotpEnrollRequest {
            shares: vec![shares[0].clone(), shares[2].clone()],
            passphrase: String::new(),
        };
        let enrolled = c.auth.totp_enroll(two).await.unwrap().into_inner();
        assert!(
            enrolled
                .otpauth_uri
                .starts_with("otpauth://totp/fta:alice?")
        );
        let secret = totp::base32_decode(&enrolled.secret_base32).unwrap();
        assert_eq!(secret.len(), 20);

        // Confirmation needs a valid code from the new secret.
        assert_eq!(
            c.auth
                .totp_confirm(pb::TotpConfirmRequest {
                    code: "000000".into()
                })
                .await
                .unwrap_err()
                .code(),
            Code::InvalidArgument
        );
        c.auth
            .totp_confirm(pb::TotpConfirmRequest {
                code: code(&secret, &clock),
            })
            .await
            .unwrap();
        let me = c
            .principals
            .who_am_i(pb::WhoAmIRequest {})
            .await
            .unwrap()
            .into_inner();
        assert!(me.totp_enrolled);

        // Now human-only operations need a code; non-human-only ones don't.
        c.vault.status(pb::VaultStatusRequest {}).await.unwrap();
        let err = c.secrets.put(put("broker/b")).await.unwrap_err();
        assert_eq!(err.code(), Code::Unauthenticated);
        assert!(
            err.message().contains("second factor required"),
            "{}",
            err.message()
        );
        // The confirmation code's step is used up (no replay); the next step's code works once.
        c.bearer.set_otp(&code(&secret, &clock)).unwrap();
        assert!(
            c.secrets
                .put(put("broker/b"))
                .await
                .unwrap_err()
                .message()
                .contains("already used")
        );
        clock.advance(DurationNs::from_secs(30));
        c.bearer.set_otp(&code(&secret, &clock)).unwrap();
        c.secrets.put(put("broker/b")).await.unwrap();
        assert!(
            c.secrets
                .put(put("broker/c"))
                .await
                .unwrap_err()
                .message()
                .contains("already used"),
            "replay refused"
        );
        c.bearer.set_otp("123456").unwrap();
        assert!(
            c.secrets
                .get(pb::GetSecretRequest {
                    path: "broker/b".into(),
                    version: 0
                })
                .await
                .unwrap_err()
                .message()
                .contains("wrong or expired")
        );

        // Reserved paths are not reachable through the secret API, and are hidden from listings.
        clock.advance(DurationNs::from_secs(30));
        c.bearer.set_otp(&code(&secret, &clock)).unwrap();
        assert_eq!(
            c.secrets
                .put(put("fta/totp/alice"))
                .await
                .unwrap_err()
                .code(),
            Code::InvalidArgument
        );
        let paths: Vec<String> = c
            .secrets
            .list(pb::ListSecretsRequest::default())
            .await
            .unwrap()
            .into_inner()
            .secrets
            .into_iter()
            .map(|s| s.path)
            .collect();
        assert_eq!(paths, vec!["broker/a", "broker/b"]);

        // While sealed, a step-up can't be checked: human-only operations wait for the unseal,
        // and unsealing itself needs no code.
        c.vault.seal(pb::VaultSealRequest {}).await.unwrap();
        let add = pb::AddPrincipalRequest {
            name: "bob".into(),
            kind: pb::PrincipalKind::Human as i32,
            roles: vec!["viewer".into()],
            owner: String::new(),
        };
        let err = c.principals.add(add.clone()).await.unwrap_err();
        assert_eq!(err.code(), Code::FailedPrecondition);
        assert!(err.message().contains("sealed"));
        c.vault.unseal(share(&shares[1])).await.unwrap();
        c.vault.unseal(share(&shares[2])).await.unwrap();
        clock.advance(DurationNs::from_secs(30));
        c.bearer.set_otp(&code(&secret, &clock)).unwrap();
        c.principals.add(add).await.unwrap();

        // Replacing the factor needs a current code (not the unseal credentials).
        clock.advance(DurationNs::from_secs(30));
        c.bearer.set_otp("999999").unwrap();
        assert_eq!(
            c.auth
                .totp_enroll(pb::TotpEnrollRequest::default())
                .await
                .unwrap_err()
                .code(),
            Code::Unauthenticated
        );
        c.bearer.set_otp(&code(&secret, &clock)).unwrap();
        let again = c
            .auth
            .totp_enroll(pb::TotpEnrollRequest::default())
            .await
            .unwrap()
            .into_inner();
        let secret2 = totp::base32_decode(&again.secret_base32).unwrap();
        clock.advance(DurationNs::from_secs(30));
        c.auth
            .totp_confirm(pb::TotpConfirmRequest {
                code: code(&secret2, &clock),
            })
            .await
            .unwrap();

        running.shutdown();
        running.wait().await.unwrap();

        // After a restart: still enrolled, starts sealed, so human-only ops wait for the unseal.
        let running = daemon::start_with(cfg.clone(), clock.clone(), kv)
            .await
            .unwrap();
        let mut c = clients(&cfg.socket_path).await;
        assert_eq!(
            c.secrets.put(put("broker/d")).await.unwrap_err().code(),
            Code::FailedPrecondition
        );
        c.vault.unseal(share(&shares[0])).await.unwrap();
        c.vault.unseal(share(&shares[1])).await.unwrap();
        clock.advance(DurationNs::from_secs(30));
        c.bearer.set_otp(&code(&secret2, &clock)).unwrap();
        c.secrets.put(put("broker/d")).await.unwrap();
        running.shutdown();
        running.wait().await.unwrap();
    });
}
