//! MuseMaid plugins. Phase 1 ports pure logic for `dc` and `ip`
//! (plus `sum` argument parsing) and registers descriptor plugins so
//! dispatch/help wiring is exercised end to end.
//!
//! Phase 3 (worker B) wires real backends behind `eatx` (`-x`),
//! `speednext` (`-s`) and `sum` (`-sum`): image compositing,
//! Cloudflare measurement through the egress proxy, and the
//! `data/sum` file-IPC protocol. This crate still cannot touch
//! Telegram — steps that need the transport (history fetch, avatar
//! download, photo/document send, inline-bot result, rich edit,
//! command deletion) are expressed as per-plugin transport-action
//! types in each module, with the exact `musemaid-core` additions they
//! need documented there. `PluginOutcome` today only has
//! `Edit`/`Reply`/`None`, so handlers fall back to the same text
//! edits Python makes when its media/inline paths fail.

pub mod dc;
pub mod dme;
pub mod ip;
pub mod nmsl;
pub mod service;
pub mod sum_args;
pub mod builtins_b;

use musemaid_core::plugin::{BoxFuture, CommandContext, Plugin, PluginOutcome, Registry};
use std::sync::Arc;

macro_rules! stub_plugin {
    ($struct_name:ident, $name:literal, $desc:literal) => {
        pub struct $struct_name;
        impl Plugin for $struct_name {
            fn name(&self) -> &'static str {
                $name
            }
            fn description(&self) -> &'static str {
                $desc
            }
            fn handle<'a>(
                &'a self,
                _ctx: &'a CommandContext,
            ) -> BoxFuture<'a, PluginOutcome> {
                Box::pin(async {
                    PluginOutcome::Edit(concat!(
                        $name,
                        ": not wired yet (MuseMaid-Rust Phase 1 scaffold)"
                    )
                    .to_string())
                })
            }
        }
    };
}

stub_plugin!(DcPlugin, "dc", "查看本群dc分布, 查看你回复的人在哪个dc");
stub_plugin!(IpPlugin, "ip", "IPINFO （或者回复一句话）");

/// Registry with every Phase 1 plugin registered, plus the Phase 3
/// backend-wired `-x` / `-s` / `-sum`.
pub fn default_registry() -> Registry {
    let mut r = Registry::new();
    r.register(Arc::new(DcPlugin));
    r.register(Arc::new(IpPlugin));
    r.register(Arc::new(sum::SumPlugin::new()));
    r.register(Arc::new(eatx::EatxPlugin::new()));
    r.register(Arc::new(speednext::SpeednextPlugin::new()));
    r.register(Arc::new(dme::DmePlugin::new()));
    r.register(Arc::new(nmsl::NmslPlugin::new()));
    r.register(Arc::new(service::ServicePlugin::new()));
    r
}

/// Run blocking backend work (subprocess measurement, image
/// compositing, file-IPC polling) on a dedicated thread so a
/// handler future never stalls the transport executor for the
/// seconds-to-minutes these plugins take. musemaid-plugins has no tokio
/// dependency, so this is a minimal waker-bridged thread future;
/// if musemaid-core later gives handlers a `spawn_blocking` facility,
/// this helper goes away.
pub(crate) fn run_blocking<T, F>(f: F) -> BoxFuture<'static, T>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Mutex;
    use std::task::{Context, Poll, Waker};

    struct Shared<T> {
        result: Option<T>,
        waker: Option<Waker>,
    }
    struct BlockingFuture<T> {
        shared: Arc<Mutex<Shared<T>>>,
    }
    impl<T> Future for BlockingFuture<T> {
        type Output = T;
        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
            let mut shared = self.shared.lock().unwrap();
            match shared.result.take() {
                Some(v) => Poll::Ready(v),
                None => {
                    shared.waker = Some(cx.waker().clone());
                    Poll::Pending
                }
            }
        }
    }

    let shared = Arc::new(Mutex::new(Shared {
        result: None,
        waker: None,
    }));
    let worker = Arc::clone(&shared);
    std::thread::spawn(move || {
        let value = f();
        let waker = {
            let mut shared = worker.lock().unwrap();
            shared.result = Some(value);
            shared.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    });
    Box::pin(BlockingFuture { shared })
}

/// `$HOME/<rel>`. Backend default paths mirror the Python
/// deployment layout under `~/musemaid/...`; every one is
/// overridable by env var so cutover can point them elsewhere
/// without a rebuild.
///
/// HOME is unset under systemd, and a bare relative fallback
/// silently resolved under the unit's WorkingDirectory
/// (`~/musemaid-deploy/data/sum`), where the sum
/// hook never looks. Fall back to the home directory implied by
/// the executable path (`/home/<user>/.../bin/musemaid`) before
/// giving up to `./<rel>`.
pub(crate) fn home_join(rel: &str) -> std::path::PathBuf {
    if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
        return std::path::PathBuf::from(home).join(rel);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(home) = home_from_exe(&exe) {
            return home.join(rel);
        }
    }
    std::path::PathBuf::from(rel)
}

/// `/home/<user>/anything` -> `/home/<user>`.
pub(crate) fn home_from_exe(exe: &std::path::Path) -> Option<std::path::PathBuf> {
    let mut comps = exe.components();
    // RootDir, "home", "<user>", ...
    match (comps.next(), comps.next(), comps.next()) {
        (
            Some(std::path::Component::RootDir),
            Some(std::path::Component::Normal(home)),
            Some(std::path::Component::Normal(user)),
        ) if home == "home" => Some(std::path::PathBuf::from("/home").join(user)),
        _ => None,
    }
}

/// Env var override if set and non-empty, else `$HOME/<rel>`.
pub(crate) fn env_or_home(var: &str, rel: &str) -> std::path::PathBuf {
    match std::env::var_os(var) {
        Some(v) if !v.is_empty() => std::path::PathBuf::from(v),
        _ => home_join(rel),
    }
}

/// Egress proxy from the environment, Python speednext order:
/// `HTTPS_PROXY` then `https_proxy`. The value (which may carry
/// credentials) is only ever handed to curl as an argument, never
/// logged or formatted into messages.
pub(crate) fn proxy_from_env() -> Option<String> {
    for key in ["HTTPS_PROXY", "https_proxy"] {
        if let Ok(v) = std::env::var(key) {
            let v = v.trim();
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

/// CA bundle for the egress proxy's TLS interception, mirroring
/// Python `_ssl_context`: `$SSL_CERT_FILE` if it exists, else the
/// hatch egress bundle if present, else system roots.
pub(crate) fn ca_file_from_env() -> Option<std::path::PathBuf> {
    if let Ok(cafile) = std::env::var("SSL_CERT_FILE") {
        let p = std::path::PathBuf::from(cafile);
        if p.exists() {
            return Some(p);
        }
    }
    let p = std::path::PathBuf::from("/run/hatch/egress-tls/ca-bundle.pem");
    p.exists().then_some(p)
}

/// Base curl arguments shared by the HTTP backends: silent,
/// Python httpx connect timeout, explicit proxy (or `--noproxy *`
/// so curl does not pick up env proxies Python would ignore with
/// `trust_env=False`), and the egress CA bundle when present.
pub(crate) fn curl_base_args(
    proxy: Option<&str>,
    ca_file: Option<&std::path::Path>,
) -> Vec<String> {
    let mut args = vec![
        "-s".to_string(),
        "--connect-timeout".to_string(),
        "10".to_string(),
    ];
    match proxy {
        Some(p) => {
            args.push("-x".to_string());
            args.push(p.to_string());
        }
        None => {
            args.push("--noproxy".to_string());
            args.push("*".to_string());
        }
    }
    if let Some(ca) = ca_file {
        args.push("--cacert".to_string());
        args.push(ca.display().to_string());
    }
    args
}

pub mod autochangename;

pub mod builtins_a;

pub mod builtins_c;

pub mod eatx;

pub mod speednext;

pub mod sum;

#[cfg(test)]
mod home_tests {
    use super::home_from_exe;
    use std::path::{Path, PathBuf};

    #[test]
    fn home_from_deploy_exe() {
        assert_eq!(
            home_from_exe(Path::new("/home/hatch/musemaid-deploy/bin/musemaid")),
            Some(PathBuf::from("/home/hatch"))
        );
        assert_eq!(home_from_exe(Path::new("/usr/local/bin/musemaid")), None);
        assert_eq!(home_from_exe(Path::new("relative/musemaid")), None);
    }
}
