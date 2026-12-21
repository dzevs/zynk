use super::*;
use crate::test_support::TestTempDir;
use serde_json::json;
use std::{fs, os::unix::fs::PermissionsExt};
use tokio::time::{sleep, timeout};

mod auto_recovery;
mod hardening;
mod loaded;
mod recovery;

static BACKGROUND_PHASE_BUDGET: std::sync::LazyLock<Duration> =
    std::sync::LazyLock::new(RexAdapter::fixture_background_phase_budget);

fn background_wait(phases: u32) -> Duration {
    *BACKGROUND_PHASE_BUDGET * phases + READINESS_INTERVAL
}

fn recovery_wait() -> Duration {
    background_wait(4)
}

impl Runtime {
    pub(in crate::service) fn fixture_background_wait(phases: u32) -> Duration {
        background_wait(phases)
    }
}

#[tokio::test]
async fn rex_read_cost_future_size_of_prepare_outbound_is_bounded() {
    let fixture = Fixture::new().await;
    let phase = fixture.runtime.prepare_outbound(
        Qualifier::Peer,
        "owned".into(),
        Instant::now() + Duration::from_secs(35),
    );
    let bytes = std::mem::size_of_val(&phase);
    // The measured future is never polled: the owned fixture only supplies
    // its receiver, and no inspection/Hello/Resolve/Submit is executed.
    eprintln!("prepare_outbound future size (bytes): {bytes}");
    assert!(
        bytes <= 32 * 1024,
        "prepare_outbound future is {bytes} bytes"
    );
}

#[tokio::test]
async fn rex_read_cost_local_scope_suppresses_background_probe_and_releases_it() {
    let fixture = Fixture::new_role(RexLinkRole::Attached).await;
    fs::write(fixture.temp.path().join("hold-local"), b"").unwrap();
    let rex = fixture.runtime.rex.clone();
    let local = tokio::spawn(async move { rex.inventory(RexAdapter::deadline()).await });
    assert!(fixture.wait_file("entered", Duration::from_secs(3)).await);
    let during = *fixture.runtime.foreground.borrow();
    let probe = fixture
        .runtime
        .rex
        .inspect_link(
            LinkSide::Attached,
            &PairPaths::from(&fixture.runtime.config),
            RexAdapter::deadline(),
            Some(fixture.runtime.foreground.subscribe()),
        )
        .await
        .err()
        .expect("background probe must yield");
    fs::write(fixture.temp.path().join("release"), b"").unwrap();
    // This data fixture deliberately has no terminal catalog; the read's
    // error must release suppression just as a successful scope would.
    assert!(local.await.unwrap().is_err());
    assert_eq!(during, 1);
    assert!(probe.message.contains("yielded"), "{probe:?}");
    assert_eq!(*fixture.runtime.foreground.borrow(), 0);
}

#[tokio::test]
async fn rex_read_cost_cancelled_local_scope_releases_probe_suppression() {
    let fixture = Fixture::new_role(RexLinkRole::Attached).await;
    fs::write(fixture.temp.path().join("hold-local"), b"").unwrap();
    let rex = fixture.runtime.rex.clone();
    let local = tokio::spawn(async move { rex.inventory(RexAdapter::deadline()).await });
    assert!(fixture.wait_file("entered", Duration::from_secs(3)).await);
    let during = *fixture.runtime.foreground.borrow();
    local.abort();
    assert!(local.await.unwrap_err().is_cancelled());
    assert_eq!(during, 1);
    assert_eq!(*fixture.runtime.foreground.borrow(), 0);
}

const SESSION: &str = "session:00000000-0000-0000-0000-000000000001";
const DIAL: &str = "block:00000000-0000-0000-0000-000000000001";
const LISTEN: &str = "block:00000000-0000-0000-0000-000000000002";
const OTHER_DIAL: &str = "block:00000000-0000-0000-0000-000000000003";
const OWNER: &str = "client:00000000-0000-0000-0000-000000000001";
const NEW_OWNER: &str = "client:00000000-0000-0000-0000-000000000002";
const FRESH_OWNER: &str = "client:00000000-0000-0000-0000-000000000004";
const LABEL: &str = "owned-peer";
const NEW_SESSION: &str = "session:00000000-0000-0000-0000-000000000002";

struct Fixture {
    temp: TestTempDir,
    runtime: Arc<Runtime>,
}

impl Fixture {
    async fn new() -> Self {
        Self::new_role(RexLinkRole::Holder).await
    }

    async fn new_role(role: RexLinkRole) -> Self {
        Self::with_peer_names(role, "fixture-peer", "peer-store").await
    }

    async fn with_peer_names(role: RexLinkRole, host_id: &str, peer_instance: &str) -> Self {
        let temp = TestTempDir::new();
        let root = temp.path();
        let config = RexLinkConfig {
            role,
            label: (role == RexLinkRole::Holder).then(|| LABEL.into()),
            peer_instance: peer_instance.into(),
            holder_dir: root.join("hold"),
            attached_dir: root.join("peer"),
        };
        let paths = PairPaths::from(&config);
        let pid = std::process::id();
        let euid = unsafe { libc::geteuid() };
        let local_socket = root.join("unused.sock");
        let local_status = json!({"host_id":"fixture-local","instance_id":"local-run","pid":pid,
            "session_count":1,"api_revision":31,"listeners":[{"endpoint":format!("unix://{}",local_socket.display()),
                "transport":"unix","admission":"peer_credentials","primary":true,"addresses":[local_socket]}]});
        let local_caller = json!({"principal":{"kind":"peer","transport":"unix","uid":euid}});
        let peer_status = json!({"host_id":host_id,"instance_id":"peer-run","pid":123,
            "api_revision":31,"session_count":1});
        let version = json!({"rex_version":"1.0.1","api_revision":31,"dirty":false,"commit":"fd6318a2a8b1aeb29f554dc25d55aaaa8febbdb0"});
        let forwards = json!({"forwards":[
            {"session_id":SESSION,"block_id":DIAL,"direction":"local","state":"active","client":OWNER,
                "listen":paths.dial_listen,"connect":paths.dial_target},
            {"session_id":SESSION,"block_id":LISTEN,"direction":"remote","state":"active","client":OWNER,
                "listen":paths.reverse_listen,"connect":paths.reverse_target},
        ]});
        let blocks = json!({"blocks":[
            {"block_id":DIAL,"creator_name":"com.superlogical.tunnel","flavor":"com.superlogical.tunnel.dial","owner":OWNER},
            {"block_id":LISTEN,"creator_name":"com.superlogical.tunnel","flavor":"com.superlogical.tunnel.listen","owner":OWNER},
        ]});
        let clients = json!({"clients":[{"client_id":OWNER,"connection_state":"connected"}]});
        let dial = json!({"flavor":"dial","target":paths.dial_target,"client_address":paths.dial_listen,"last_owner":OWNER,"connections":0});
        let listen = json!({"flavor":"listen","address":paths.reverse_listen,"client_target":paths.reverse_target,"last_owner":OWNER,"connections":0});
        let without_last_owner = |mut tunnel: serde_json::Value| {
            tunnel.as_object_mut().unwrap().remove("last_owner");
            tunnel
        };
        let dial_unowned = without_last_owner(dial.clone());
        let listen_unowned = without_last_owner(listen.clone());
        let registry = json!({"warnings":[],"hosts":[{"host":{"label":LABEL},"held":false}]});
        let mut orphaned = forwards.clone();
        for forward in orphaned["forwards"].as_array_mut().unwrap() {
            forward["state"] = "orphaned".into();
            forward.as_object_mut().unwrap().remove("client");
        }
        let mut changed = orphaned.clone();
        changed["forwards"][0]["block_id"] = OTHER_DIAL.into();
        let mut orphan_blocks = blocks.clone();
        for block in orphan_blocks["blocks"].as_array_mut().unwrap() {
            block.as_object_mut().unwrap().remove("owner");
        }
        let reachable = json!({"hosts":[{"label":LABEL,"status":"reachable"}]});
        let created = json!({"session_id":SESSION,"initial_windows":[]});
        assert!(!root.display().to_string().contains('\''));
        let script = format!(
            r#"#!/bin/sh
set -eu
root='{root}'
shift 5
scope=local
if [ "$1" = -S ]; then
  [ "$2" = '{LABEL}' ] || exit 2
  shift 2
  scope=linked
fi
case "$1 ${{2-}}" in
  'hosts check') scope=linked;;
  'forward new')
    # Both readiness markers must describe the PID from this launch.
    printf '%s\n' "$$" > "$root/forward-pid.tmp" && /bin/mv "$root/forward-pid.tmp" "$root/forward-pid" || exit 1
    if [ -f "$root/active" ]; then
      : > "$root/replaced"
    else
      : > "$root/active"
    fi
    case " $* " in *' {NEW_SESSION} '*) : > "$root/cold-forward"; /bin/rm -f "$root/closed";; esac
    if [ -f "$root/wrong-host-now" ]; then : > "$root/remapped-forward"; fi
    if [ -f "$root/roster-forward-exe" ]; then
      export ZYNK_TEST_ROSTER_FORWARD="$root"
      exec "$(/bin/cat "$root/roster-forward-exe")" --exact service::link::tests::loaded::roster_on_verify::v9_g1_holder_first_verified_hello_warms_once_without_demand
    fi
    exec /bin/sleep 30;;
esac
if {{ [ -f "$root/hold-$scope" ] || {{ [ -f "$root/hold-hosts-check" ] && [ "$1 ${{2-}}" = 'hosts check' ]; }}; }} && /bin/mkdir "$root/claimed" 2>/dev/null; then
  : > "$root/entered"
  while [ ! -f "$root/release" ]; do /bin/sleep 0.01; done
fi
if [ -f "$root/budget-latency" ]; then
  if [ "$scope" = linked ]; then : > "$root/budget-read-entered"; fi
  /bin/sleep 0.100
  if [ "$scope" = linked ]; then /bin/sleep 0.300; fi
elif [ "$scope" = linked ]; then /bin/sleep 0.225; fi
out() {{
  if [ -f "$root/cold-forward" ]; then
    printf '%s\n' "$1" | /usr/bin/sed 's/{SESSION}/{NEW_SESSION}/g; s/{OWNER}/{NEW_OWNER}/g'
  elif [ -f "$root/replaced" ] && [ -f "$root/replace-blocks" ]; then
    printf '%s\n' "$1" | /usr/bin/sed 's/{OWNER}/{NEW_OWNER}/g; s/{DIAL}/{OTHER_DIAL}/g'
  elif [ -f "$root/replaced" ] && [ -f "$root/fresh-replacement-owner" ]; then
    printf '%s\n' "$1" | /usr/bin/sed 's/{OWNER}/{FRESH_OWNER}/g'
  elif {{ [ -f "$root/replaced" ] || [ -f "$root/restarted-rex" ]; }} && [ ! -f "$root/keep-old-owner" ]; then
    printf '%s\n' "$1" | /usr/bin/sed 's/{OWNER}/{NEW_OWNER}/g'
  else
    printf '%s\n' "$1"
  fi
}}
orphan() {{
  [ -f "$root/lost" ] && [ ! -f "$root/replaced" ]
}}
case "$scope $*" in
  *' events --json')
    : > "$root/events-started"
    if [ -p "$root/events-input" ]; then exec /bin/cat "$root/events-input"; fi
    exec /bin/sleep 30;;
  'local hosts list --json')
    if [ -f "$root/fail-registry" ]; then
      : > "$root/registry-failed"
      exit 1
    fi
    if [ -f "$root/auto-registry-after-catalog" ] && [ -f "$root/absence-read" ]; then exit 1; fi
    : > "$root/registry-seen"
    if [ -f "$root/cold-wrong-host" ] && [ -f "$root/absence-read" ]; then
      : > "$root/wrong-host-now"
    fi
    printf '%s\n' '{registry}';;
  'linked hosts check {LABEL} --json') printf '%s\n' '{reachable}';;
  'local api call server.status -') /bin/cat >/dev/null; printf '%s\n' '{local_status}';;
  'local api call server.whoami -') /bin/cat >/dev/null; printf '%s\n' '{local_caller}';;
  'linked api call server.status -') /bin/cat >/dev/null
    if [ -f "$root/wrong-host-now" ]; then printf '%s\n' '{peer_status}' | /usr/bin/sed 's/"host_id":"[^"]*"/"host_id":"different-peer"/';
    elif [ -f "$root/change-absence-scope" ] && [ -f "$root/absence-read" ]; then
      printf '%s\n' '{peer_status}' | /usr/bin/sed 's/peer-run/peer-other-run/g'
    elif [ -f "$root/change-absence-count" ] && [ -f "$root/absence-read" ]; then
      printf '%s\n' '{peer_status}' | /usr/bin/sed 's/"session_count":1/"session_count":2/'
    elif [ -f "$root/restarted-rex-again" ]; then printf '%s\n' '{peer_status}' | /usr/bin/sed 's/peer-run/peer-newer-run/g; s/"pid":123/"pid":125/';
    elif [ -f "$root/restarted-rex" ]; then printf '%s\n' '{peer_status}' | /usr/bin/sed 's/peer-run/peer-new-run/g';
    else printf '%s\n' '{peer_status}'; fi
    if [ -f "$root/arm-first-probe" ] && [ -f "$root/created" ] && [ -f "$root/forward-pid" ]; then
      while [ ! -f "$root/active" ]; do /bin/sleep 0.01; done
      : > "$root/hold-linked"
    fi;;
  *'api call server.version -') /bin/cat >/dev/null; printf '%s\n' '{version}';;
  *'forward ls -A --json')
    [ "$scope" != local ] || [ ! -f "$root/fail-local-forwards" ]
    if [ -f "$root/auto-recovery" ] && [ -f "$root/destroy-params" ] && [ ! -f "$root/cold-forward" ]; then
      printf '%s\n' '{{"forwards":[]}}'
    elif [ -f "$root/destroyed-outside" ] && [ ! -f "$root/cold-forward" ]; then
      if [ -f "$root/occupied-tuple" ]; then printf '%s\n' '{forward_half}';
      else printf '%s\n' '{{"forwards":[]}}'; fi
    elif orphan; then
      if [ -f "$root/changed-pair" ]; then printf '%s\n' '{changed}'; else printf '%s\n' '{orphaned}'; fi
    elif [ -f "$root/active" ]; then out '{forwards}'; else printf '%s\n' '{{"forwards":[]}}'; fi;;
  'linked api call session.create -') /bin/cat >/dev/null
    printf '%s\n' create >> "$root/create-history"
    if [ -f "$root/remap-before-create" ]; then : > "$root/wrong-host-now"; fi
    if [ -f "$root/wrong-host-now" ]; then : > "$root/remapped-create"; fi
    : > "$root/created"
    if [ -f "$root/hold-create-receipt" ]; then
      while [ ! -f "$root/release-create" ]; do /bin/sleep 0.01; done
    fi
    if [ -f "$root/destroyed-outside" ] || {{ [ -f "$root/auto-recovery" ] && [ -f "$root/destroy-params" ]; }}; then
      printf '%s\n' '{{"session_id":"{NEW_SESSION}","initial_windows":[]}}'
    else printf '%s\n' '{created}'; fi
    if [ -f "$root/remap-before-forward" ]; then : > "$root/wrong-host-now"; fi
    if [ -f "$root/break-after-create" ]; then /bin/chmod 600 "$0"; fi;;
  'linked api call session.list -') /bin/cat >/dev/null
    [ ! -f "$root/auto-cleanup-unreachable" ] || exit 3
    : > "$root/absence-read"
    if [ -f "$root/hold-absence" ]; then
      while [ ! -f "$root/release-absence" ]; do /bin/sleep 0.01; done
    fi
    if [ -f "$root/auto-recovery" ] && [ -f "$root/destroy-params" ]; then
      if [ -f "$root/cold-forward" ]; then printf '%s\n' '{{"sessions":[{{"session_id":"{NEW_SESSION}","label":"new carrier"}}]}}';
      else printf '%s\n' '{{"sessions":[]}}'; fi
    elif [ -f "$root/still-listed" ] || [ ! -f "$root/destroyed-outside" ]; then
      printf '%s\n' '{{"sessions":[{{"session_id":"{SESSION}","label":"old carrier"}}]}}'
    elif [ -f "$root/cold-forward" ]; then
      printf '%s\n' '{{"sessions":[{{"session_id":"{NEW_SESSION}","label":"new carrier"}}]}}'
    elif [ -f "$root/incomplete-catalog" ]; then printf '%s\n' '{{}}'
    else printf '%s\n' '{{"sessions":[]}}'; fi;;
  'linked api call session.list_blocks -')
    params="$(/bin/cat)"
    [ ! -f "$root/auto-cleanup-unreachable" ] || exit 3
    # The newly confirmed session is empty until its own forward is launched.
    # Never answer its proof with the old orphan pair's blocks.
    if [ -f "$root/created" ]; then
      if [ ! -f "$root/forward-pid" ]; then printf '%s\n' '{{"blocks":[]}}'; exit 0; fi
      if [ ! -f "$root/cold-forward" ]; then
        case "$params" in
          *'{NEW_SESSION}'*) printf '%s\n' '{{"blocks":[]}}'; exit 0;;
        esac
      fi
    fi
    if [ -f "$root/auto-extra-block" ]; then printf '%s\n' '{extra_blocks}'; exit 0; fi
    if [ -f "$root/auto-blocks-null" ]; then printf '%s\n' '{{"blocks":null}}'; exit 0; fi
    if [ -f "$root/auto-blocks-empty" ]; then printf '%s\n' '{{"blocks":[]}}'; exit 0; fi
    if [ -f "$root/auto-blocks-missing" ]; then printf '%s\n' '{{}}'; exit 0; fi
    if [ -f "$root/auto-cleanup-restart" ] && [ -f "$root/closed" ]; then : > "$root/restarted-rex"; fi
    if [ -f "$root/destroyed-outside" ]; then
      case "$params" in
        *'{SESSION}'*) printf '%s\n' 'missing fixture session (status=404 code=session_not_found)' >&2; exit 3;;
      esac
    fi
    if [ -f "$root/closed" ] || [ -f "$root/empty-owned" ]; then printf '%s\n' '{{"blocks":[]}}';
    elif orphan; then printf '%s\n' '{orphan_blocks}'; else out '{blocks}'; fi;;
  'linked api call client.list -') /bin/cat >/dev/null
    if [ -f "$root/auto-unknown-client" ]; then printf '%s\n' '{{"clients":[{{"client_id":"{OWNER}"}}]}}'; exit 0; fi
    if [ -f "$root/connected-observed-owner" ]; then : > "$root/auto-owner-checked"; fi
    if orphan && [ ! -f "$root/connected-observed-owner" ]; then
      printf '%s\n' '{{"clients":[]}}'
    else
      out '{clients}'
    fi;;
  'linked api call com.superlogical.tunnel.info -')
    case "$(/bin/cat)" in
      *'{DIAL}'*|*'{OTHER_DIAL}'*) info='{dial}'; unowned='{dial_unowned}';;
      *'{LISTEN}'*) info='{listen}'; unowned='{listen_unowned}';;
      *) exit 2;;
    esac
    if [ -f "$root/auto-connections" ]; then printf '%s\n' "$info" | /usr/bin/sed 's/"connections":0/"connections":1/'; exit 0; fi
    if {{ orphan && [ -f "$root/orphan-no-last-owner" ]; }} ||
       {{ [ -f "$root/replaced" ] && [ -f "$root/replacement-no-last-owner" ]; }}; then
      printf '%s\n' "$unowned"
    elif orphan && [ -f "$root/orphan-foreign-last-owner" ]; then
      printf '%s\n' "$info" | /usr/bin/sed 's/{OWNER}/client:00000000-0000-0000-0000-000000000003/g'
    else
      out "$info"
    fi;;
  'linked forward close '*) : > "$root/closed";;
  'linked api call session.destroy -')
    /bin/cat > "$root/destroy-params.tmp"
    /bin/mv "$root/destroy-params.tmp" "$root/destroy-params"
    printf '%s\n' '{{}}';;
  *) exit 2;;
esac
"#,
            root = root.display(),
            extra_blocks = json!({"blocks":[orphan_blocks["blocks"][0],orphan_blocks["blocks"][1],{
                "block_id":OTHER_DIAL,"creator_name":"com.superlogical.terminal","flavor":"shell","owner":null
            }]}),
            forward_half = json!({"forwards":[forwards["forwards"][0]]})
        );
        let cli = root.join("latency-rex");
        fs::write(&cli, script).unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
        let runtime = Runtime::bind(
            config,
            StoreIdentity {
                backend_host_id: "fixture-local".into(),
                zynk_instance_id: "link-fixture".into(),
            },
            Arc::new(RexAdapter::fixture_cli(cli)),
            &root.join("cli.sock"),
            &root.join("ledger.db"),
            &root.join("state"),
        )
        .await
        .unwrap();
        Self {
            temp,
            runtime: Arc::new(runtime),
        }
    }

    async fn boot(&self) {
        let runtime = &self.runtime;
        let (_stop, receive) = watch::channel(false);
        let held = runtime
            .rex
            .start_holder(
                &runtime.config,
                &runtime.store,
                None,
                RexAdapter::deadline(),
                &receive,
                None,
            )
            .await;
        *runtime.holder.lock().await = holder_started(held);
        // Spawning the child can return before the shell publishes its state.
        assert!(self.wait_file("active", background_wait(1)).await);
    }

    fn mark(&self, name: &str) {
        fs::write(self.temp.path().join(name), b"").unwrap();
    }

    async fn entered(&self, bound: Duration) {
        timeout(bound, async {
            while !self.temp.path().join("entered").exists() {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }

    async fn inspect(&self) -> Result<(), SendError> {
        self.runtime
            .context(RexAdapter::deadline(), Inspection::Outbound)
            .await
            .map(|_| ())
    }

    async fn close(&self) {
        self.runtime.close(RexAdapter::deadline()).await.unwrap();
    }

    async fn wait_file(&self, name: &str, bound: Duration) -> bool {
        timeout(bound, async {
            while !self.temp.path().join(name).exists() {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .is_ok()
    }

    fn pid(&self) -> u32 {
        fs::read_to_string(self.temp.path().join("forward-pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }

    async fn maintain_job(
        &self,
    ) -> (
        watch::Sender<bool>,
        tokio::task::JoinHandle<()>,
        crate::store::writer::WriterTask,
    ) {
        let (stop, receive) = watch::channel(false);
        let runtime = self.runtime.clone();
        let (writer, actor) = Writer::start(
            &self.temp.path().join("actor.db"),
            runtime.store.clone(),
            "test-link".into(),
        )
        .await
        .unwrap();
        let job = tokio::spawn(async move { runtime.maintain(writer, receive).await });
        (stop, job, actor)
    }
}

#[tokio::test]
async fn m3_g2_l1_startup_failure_retries_after_local_recovery() {
    let f = Fixture::new().await;
    f.mark("fail-registry");
    let (stop, maintenance, actor) = f.maintain_job().await;
    assert!(f.wait_file("registry-failed", background_wait(1)).await);
    timeout(background_wait(1), async {
        while !matches!(&*f.runtime.holder.lock().await, Holder::Away(Some(_))) {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(f.inspect().await.is_err());
    fs::remove_file(f.temp.path().join("fail-registry")).unwrap();
    let started = f
        .wait_file("active", background_wait(2) + holder_retry_delay(u32::MAX))
        .await;
    stop.send(true).unwrap();
    maintenance.await.unwrap();
    if started {
        f.inspect().await.unwrap();
    }
    f.close().await;
    actor.join_until(RexAdapter::deadline()).await.unwrap();
    assert!(started, "a transient first startup failure never retried");
}

async fn after_owned_child_loss(changed: bool) {
    let f = Fixture::new().await;
    let (stop, maintenance, actor) = Box::pin(f.maintain_job()).await;
    assert!(f.wait_file("active", background_wait(2)).await);
    timeout(background_wait(1), async {
        while !matches!(&*f.runtime.holder.lock().await, Holder::Held(..)) {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let (context, _) = Box::pin(
        f.runtime
            .context(RexAdapter::deadline(), Inspection::Outbound),
    )
    .await
    .unwrap();
    Box::pin(f.pin_then_remove_fixture_outbound()).await;
    let old = f.pid();
    let parent = crate::authority::native::snapshot(old).unwrap();
    assert_eq!(parent.parent, std::process::id());
    assert_eq!(unsafe { libc::kill(old as libc::pid_t, libc::SIGKILL) }, 0);
    if changed {
        f.mark("changed-pair");
    }
    f.mark("lost");
    assert!(Box::pin(f.inspect()).await.is_err());
    let replaced = f
        .wait_file(
            "replaced",
            if changed {
                // Keep the existing negative observation window.
                Duration::from_secs(7)
            } else {
                background_wait(1)
            },
        )
        .await;
    if replaced && !changed {
        timeout(background_wait(1), async {
            while !matches!(&*f.runtime.holder.lock().await, Holder::Held(_, None)) {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let (fresh, _) = Box::pin(
            f.runtime
                .context(RexAdapter::deadline(), Inspection::Outbound),
        )
        .await
        .unwrap();
        assert_eq!(fresh.carrier.session, context.carrier.session);
        assert_eq!(fresh.carrier.dial, context.carrier.dial);
        assert_eq!(fresh.carrier.listen, context.carrier.listen);
        assert_ne!(fresh.carrier.owner, context.carrier.owner);
        assert_ne!(f.pid(), old);
    }
    stop.send(true).unwrap();
    maintenance.await.unwrap();
    Box::pin(f.close()).await;
    actor.join_until(RexAdapter::deadline()).await.unwrap();
    assert_eq!(
        replaced, !changed,
        "only an exact orphan can acquire a fresh native child"
    );
}

#[tokio::test]
async fn m3_g2_l1_dead_child_takes_over_the_exact_retained_pair() {
    after_owned_child_loss(false).await;
}

#[tokio::test]
async fn m3_g2_l1_a_changed_orphan_is_not_adopted() {
    after_owned_child_loss(true).await;
}

#[tokio::test]
async fn m3_g2_l1_same_child_requires_a_fresh_scope_after_rex_restart() {
    let f = Fixture::new().await;
    f.boot().await;
    let (old, _) = f
        .runtime
        .context(RexAdapter::deadline(), Inspection::Status)
        .await
        .unwrap();
    let pid = f.pid();
    f.mark("restarted-rex");
    let (fresh, _) = f
        .runtime
        .context(RexAdapter::deadline(), Inspection::Status)
        .await
        .unwrap();
    assert_eq!(f.pid(), pid);
    assert_eq!(old.carrier.dial, fresh.carrier.dial);
    assert_ne!(old.carrier.owner, fresh.carrier.owner);
    assert_eq!(fresh.independently_observed_rex.unwrap().1, "peer-new-run");
    f.close().await;
}

#[tokio::test]
async fn m3_g2_l5_local_inventory_and_registry_errors_stay_local() {
    let holder = Fixture::new().await;
    holder.boot().await;
    holder.inspect().await.unwrap();
    holder.mark("fail-registry");
    let registry = holder.inspect().await.unwrap_err();
    fs::remove_file(holder.temp.path().join("fail-registry")).unwrap();
    holder.close().await;
    let attached = Fixture::new_role(RexLinkRole::Attached).await;
    attached.mark("fail-local-forwards");
    let inventory = attached.inspect().await.unwrap_err();
    assert_eq!(
        [registry.code, inventory.code],
        ["backend_unavailable", "backend_unavailable"]
    );
}

#[tokio::test]
async fn m3_g2_l6_unconfirmed_owned_startup_cleanup_is_reported_at_close() {
    let f = Fixture::new().await;
    f.mark("break-after-create");
    let (_stop, receive) = watch::channel(false);
    let started = f
        .runtime
        .rex
        .start_holder(
            &f.runtime.config,
            &f.runtime.store,
            None,
            RexAdapter::deadline(),
            &receive,
            None,
        )
        .await;
    let holder = holder_started(started);
    assert!(
        matches!(holder, Holder::Pending(_, _) | Holder::Preserved(_)),
        "unproved cleanup must retain custody"
    );
    let error = holder.unavailable();
    *f.runtime.holder.lock().await = holder;
    let close = f.runtime.close(RexAdapter::deadline()).await;
    assert!(error.message.contains(SESSION), "{}", error.message);
    assert!(
        error.message.contains("start") && error.message.contains("cleanup"),
        "{}",
        error.message
    );
    assert!(
        close.is_err(),
        "possibly leaked owned session was hidden at shutdown"
    );
}

fn trace_reads() -> tracing::subscriber::DefaultGuard {
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_ansi(false)
        .with_test_writer()
        .finish();
    tracing::subscriber::set_default(subscriber)
}

async fn arrive_during_inspection(startup: bool) {
    let _trace = trace_reads();
    let fixture = Fixture::new().await;
    let runtime = fixture.runtime.clone();
    let mut actor = None;
    let (stop, receiver) = watch::channel(false);
    let probe = if startup {
        // Hold the first probe read after the startup stamp has been returned.
        fixture.mark("arm-first-probe");
        let (writer, task) = Writer::start(
            &fixture.temp.path().join("startup.db"),
            runtime.store.clone(),
            "latency".into(),
        )
        .await
        .unwrap();
        actor = Some(task);
        tokio::spawn(async move {
            runtime.maintain(writer, receiver).await;
        })
    } else {
        fixture.boot().await;
        fixture.mark("hold-linked");
        tokio::spawn(async move {
            let _ = runtime.status().await;
        })
    };
    fixture
        .entered(if startup {
            background_wait(2)
        } else {
            Duration::from_secs(3)
        })
        .await;
    let mut foreground = fixture.runtime.foreground.subscribe();
    let started = Instant::now();
    let (inspected, ()) = tokio::join!(fixture.inspect(), async {
        timeout(
            Duration::from_secs(3),
            foreground.wait_for(|&readers| readers > 0),
        )
        .await
        .unwrap()
        .unwrap();
        fixture.mark("release");
    });
    let elapsed = started.elapsed();
    let _ = stop.send(true);
    timeout(
        if startup {
            background_wait(1)
        } else {
            Duration::from_secs(5)
        },
        probe,
    )
    .await
    .unwrap()
    .unwrap();
    if let Some(actor) = actor {
        actor.join_until(RexAdapter::deadline()).await.unwrap();
    }
    fixture.close().await;
    assert!(
        inspected.is_ok(),
        "startup={startup} foreground={elapsed:?}: {inspected:?}"
    );
    eprintln!(
        "startup={startup}, foreground inspection wall_ms={}",
        elapsed.as_millis()
    );
}

#[tokio::test]
async fn m3_link_latency_foreground_does_not_pay_for_an_in_flight_inspection() {
    arrive_during_inspection(false).await;
}

#[tokio::test]
async fn m3_link_latency_first_probe_does_not_consume_startup_send_budget() {
    arrive_during_inspection(true).await;
}

#[tokio::test]
async fn m3_link_latency_link_readback_uses_less_than_half_the_read_budget() {
    let _trace = trace_reads();
    let fixture = Fixture::new().await;
    fixture.boot().await;
    let started = Instant::now();
    let budget = RexAdapter::deadline() - started;
    fixture.inspect().await.unwrap();
    let elapsed = started.elapsed();
    fixture.close().await;
    assert!(
        elapsed < budget / 2,
        "inspection {elapsed:?}, budget {budget:?}"
    );
    eprintln!("single inspection wall_ms={}", elapsed.as_millis());
}

#[tokio::test]
async fn m3_link_latency_reports_the_linked_operation_not_a_local_read() {
    let _trace = trace_reads();
    let fixture = Fixture::new().await;
    fixture.boot().await;
    fixture.inspect().await.unwrap();
    fixture.mark("hold-hosts-check");
    let error = fixture
        .runtime
        .context(RexAdapter::deadline(), Inspection::Outbound)
        .await
        .err()
        .unwrap();
    assert!(fixture.temp.path().join("entered").exists());
    fixture.mark("release");
    fixture.close().await;
    assert_eq!(error.code, "backend_host_unreachable");
    assert!(
        error.message.contains("hosts check")
            && error.message.contains(LABEL)
            && !error.message.contains("local"),
        "{error:?}"
    );
    let context = error.context.unwrap();
    assert_eq!(context["rex_operation"], "hosts check");
    assert_eq!(context["rex_scope"], "linked");
}

#[tokio::test]
async fn m3_last_slice_attached_empty_inventory_is_unregistered() {
    let fixture = Fixture::new_role(RexLinkRole::Attached).await;
    let error = fixture
        .runtime
        .outbound_to(Qualifier::Peer, RexAdapter::deadline())
        .await
        .err()
        .unwrap();
    assert_eq!(error.code, "backend_host_unregistered", "{error:?}");
    assert!(!fixture.temp.path().join("peer/peer-out.sock").exists());
}

#[tokio::test]
async fn crosshost_peer_instance_enters_inspection_on_both_roles() {
    for role in [RexLinkRole::Holder, RexLinkRole::Attached] {
        let fixture = Fixture::new_role(role).await;
        let runtime = &fixture.runtime;
        let before = runtime.inspections.load(Ordering::Relaxed);
        let error = runtime
            .outbound_to(Qualifier::Name("unknown"), RexAdapter::deadline())
            .await
            .err()
            .unwrap();
        assert_eq!(error.code, "backend_host_unregistered");
        assert_eq!(runtime.inspections.load(Ordering::Relaxed), before);

        // There is no carrier. The configured name must still reach the
        // ordinary carrier check, unlike an unregistered name.
        assert!(runtime
            .outbound_to(Qualifier::Name("peer-store"), RexAdapter::deadline())
            .await
            .is_err());
        assert_eq!(
            runtime.inspections.load(Ordering::Relaxed),
            before + 1,
            "{role:?}"
        );
    }
}

#[tokio::test]
async fn crosshost_non_uuid_canonical_host_reaches_the_checked_route() {
    use crate::bridge::addressing::{parse, Address};
    let fixture = Fixture::new().await;
    fixture.boot().await;
    let Address::Remote { qualifier, .. } =
        parse("fixture-peer/rex/block:terminal", "fixture-local").unwrap()
    else {
        panic!("a remote Rex path");
    };
    let result = fixture
        .runtime
        .inspect_route(
            Some(qualifier),
            RexAdapter::deadline(),
            Inspection::Outbound,
        )
        .await;
    fixture.close().await;
    let route = result.unwrap_or_else(|error| panic!("{error:?}"));
    assert_eq!(
        route.context.independently_observed_rex.unwrap().0,
        "fixture-peer"
    );
}

#[tokio::test]
async fn crosshost_canonical_path_refuses_a_different_hosts_configured_alias() {
    use crate::bridge::addressing::{parse, Address};
    let fixture = Fixture::with_peer_names(RexLinkRole::Holder, "actual-peer", "mac").await;
    fixture.boot().await;
    let Address::Remote {
        qualifier,
        selector,
    } = parse("mac/rex/block:X", "fixture-local").unwrap()
    else {
        panic!("a remote Rex path");
    };
    let result = fixture
        .runtime
        .prepare_outbound(
            qualifier,
            selector.to_owned(),
            Instant::now() + Duration::from_secs(12),
        )
        .await;
    fixture.close().await;
    let refusal = result.err().expect("canonical host mac is absent");
    assert_eq!(refusal.code, "backend_host_unregistered", "{refusal:?}");
}

#[tokio::test]
async fn m3_fixture_forward_pid_is_published_atomically() {
    let fixture = Fixture::new().await;
    let script = fs::read_to_string(fixture.temp.path().join("latency-rex")).unwrap();
    let publications: Vec<_> = script
        .lines()
        .filter(|line| line.contains("forward-pid") && line.contains('>'))
        .map(str::trim)
        .collect();
    assert_eq!(
        publications,
        [
            r#"printf '%s\n' "$$" > "$root/forward-pid.tmp" && /bin/mv "$root/forward-pid.tmp" "$root/forward-pid" || exit 1"#
        ]
    );
}

#[tokio::test]
async fn m3_fixture_forward_pid_precedes_readiness_markers() {
    let fixture = Fixture::new().await;
    let script = fs::read_to_string(fixture.temp.path().join("latency-rex")).unwrap();
    let (_, forward) = script.split_once("  'forward new')\n").unwrap();
    let (forward, _) = forward.split_once("\n    exec /bin/sleep 30;;").unwrap();
    let line_for = |statement: &str| {
        forward
            .lines()
            .position(|line| line.contains(statement))
            .unwrap_or_else(|| panic!("missing forward statement: {statement}"))
    };
    let publish = line_for(r#"/bin/mv "$root/forward-pid.tmp" "$root/forward-pid""#);
    for marker in ["active", "replaced", "cold-forward", "remapped-forward"] {
        let ready = line_for(&format!(r#": > "$root/{marker}""#));
        assert!(
            publish < ready,
            "{marker} is visible before the current PID"
        );
    }
    let (_, status) = script
        .split_once("  'linked api call server.status -')")
        .unwrap();
    let (status, _) = status.split_once(";;").unwrap();
    let active = status
        .find(r#"while [ ! -f "$root/active" ]"#)
        .expect("probe hold waits for the forward's active marker");
    let hold = status.find(r#": > "$root/hold-linked""#).unwrap();
    assert!(
        active < hold,
        "the startup probe hold is visible before the PID"
    );
}

#[tokio::test]
async fn m3_fixture_destroy_reply_follows_atomic_params() {
    let fixture = Fixture::new().await;
    let script = fs::read_to_string(fixture.temp.path().join("latency-rex")).unwrap();
    let (_, destroy) = script
        .split_once("  'linked api call session.destroy -')")
        .unwrap();
    let (destroy, _) = destroy.split_once(";;").unwrap();
    let commands: Vec<_> = destroy
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    assert_eq!(
        commands,
        [
            r#"/bin/cat > "$root/destroy-params.tmp""#,
            r#"/bin/mv "$root/destroy-params.tmp" "$root/destroy-params""#,
            r#"printf '%s\n' '{}'"#,
        ]
    );
}

#[tokio::test]
async fn m3_fixture_registry_failure_precedes_failure_readiness() {
    let fixture = Fixture::new().await;
    let script = fs::read_to_string(fixture.temp.path().join("latency-rex")).unwrap();
    let (_, registry) = script.split_once("  'local hosts list --json')\n").unwrap();
    let (registry, _) = registry.split_once(";;").unwrap();
    assert!(
        registry.contains(
            "if [ -f \"$root/fail-registry\" ]; then\n      : > \"$root/registry-failed\"\n      exit 1\n    fi"
        ),
        "failure readiness did not follow a fixed failure decision"
    );
}
