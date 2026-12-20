use super::*;
use crate::{
    adapters::{InputEffect, InputPolicy, InputResult, ProgramStatus},
    authority::fixture_read_sender,
    test_support::TestTempDir,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    },
};
use tokio::{net::UnixListener, process::Child, sync::oneshot, task::JoinSet};
use tokio_tungstenite::{accept_hdr_async, tungstenite::Message};

mod compatibility;
mod rrc;

#[test]
fn rex_read_cost_future_sizes_of_adapter_phases_are_bounded() {
    let adapter = RexAdapter::new();
    let deadline = RexAdapter::deadline();
    let paths = link::PairPaths {
        dial_listen: "/unpolled/a".into(),
        dial_target: "/unpolled/b".into(),
        reverse_listen: "/unpolled/c".into(),
        reverse_target: "/unpolled/d".into(),
    };
    // Construct, measure and drop; none of these futures is polled, so no
    // CLI, socket, native proof or input operation runs in this size guard.
    let sizes = [
        (
            "read_scope",
            std::mem::size_of_val(&adapter.read_scope(deadline)),
            8 * 1024,
        ),
        (
            "read_scope_with",
            std::mem::size_of_val(
                &adapter.read_scope_with(Cli::fixture_at("/unpolled/rex".into()), deadline),
            ),
            8 * 1024,
        ),
        (
            "inspect_link",
            std::mem::size_of_val(&adapter.inspect_link(
                link::LinkSide::Attached,
                &paths,
                deadline,
                None,
            )),
            8 * 1024,
        ),
        (
            "local_resolve",
            std::mem::size_of_val(&adapter.resolve_local("block:unpolled")),
            32 * 1024,
        ),
    ];
    eprintln!("adapter phase future sizes (bytes): {sizes:?}");
    for (name, bytes, ceiling) in sizes {
        assert!(
            bytes <= ceiling,
            "{name} future {bytes} exceeds {ceiling} bytes"
        );
    }
}

pub(crate) struct Fixture {
    temp: TestTempDir,
    pub(crate) adapter: RexAdapter,
    children: Vec<Child>,
    roots: Vec<Snapshot>,
    stop: oneshot::Sender<()>,
    rebind: tokio::sync::mpsc::UnboundedSender<(UnixListener, oneshot::Sender<()>)>,
    server: tokio::task::JoinHandle<()>,
    paths: link::PairPaths,
    mode: Arc<Mutex<&'static str>>,
    requests: Arc<Mutex<Vec<String>>>,
    connections: Arc<AtomicUsize>,
    entered: tokio::sync::watch::Sender<usize>,
    release: Arc<tokio::sync::Notify>,
    model: Arc<Mutex<Value>>,
    frames: Arc<Mutex<Vec<Value>>>,
    active: tokio::sync::watch::Sender<usize>,
    reply_sent: tokio::sync::watch::Sender<usize>,
}

struct ActivePeer(tokio::sync::watch::Sender<usize>);
impl Drop for ActivePeer {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n -= 1);
    }
}

impl Fixture {
    pub(crate) fn update_pending_model(&self, edit: impl FnOnce(&mut Value)) {
        edit(&mut self.model.lock().unwrap());
        self.publish_model();
    }

    pub(crate) async fn with_address_literals(host: &str, labels: &[&str], live: bool) -> Self {
        let fixture = Self::configured(labels.len() + 1, host, true).await;
        {
            let mut model = fixture.model.lock().unwrap();
            for (index, label) in labels.iter().enumerate() {
                let id = format!("00000000-0000-0000-0000-{:012}", index + 11);
                model["pages"][format!("session:{id}")]["blocks"][0]["label"] = (*label).into();
                if !live {
                    model["processes"][format!("block:{id}")] =
                        json!({"child": null, "last_exit": {"exit_code": 0}});
                }
            }
        }
        fixture.publish_model();
        fixture
    }

    async fn new(n: usize) -> Self {
        Self::configured(n, "host", false).await
    }

    async fn configured(n: usize, host: &str, uuid_routes: bool) -> Self {
        Self::configured_with(n, host, uuid_routes, |_| {}, true).await
    }

    async fn configured_with(
        n: usize,
        host: &str,
        uuid_routes: bool,
        configure: impl FnOnce(&mut Value),
        warm: bool,
    ) -> Self {
        let temp = TestTempDir::new();
        let path = temp.path().join("rex.sock");
        let mut listener = UnixListener::bind(&path).unwrap();
        let principal = native::snapshot(std::process::id()).unwrap();
        let mut children = Vec::new();
        let mut roots = Vec::new();
        let mut sessions = Vec::new();
        let mut pages = serde_json::Map::new();
        let mut processes = serde_json::Map::new();
        let mut statuses = serde_json::Map::new();
        for i in 0..n {
            let child = tokio::process::Command::new("/bin/sleep")
                .arg("60")
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let root = native::snapshot(child.id().unwrap()).unwrap();
            let session = if uuid_routes {
                format!("session:00000000-0000-0000-0000-{:012}", i + 10)
            } else {
                format!("session:s{i}")
            };
            let block = if uuid_routes {
                format!("block:00000000-0000-0000-0000-{:012}", i + 10)
            } else {
                format!("block:b{i}")
            };
            sessions.push(json!({"session_id":session,"label":format!("s{i}")}));
            pages.insert(session, json!({"blocks":[{"block_id":block,"creator_name":catalog::TERMINAL,"host_id":host,"label":format!("b{i}")}]}));
            processes.insert(block.clone(), json!({"child":{"pid":root.principal.pid,"user_id":root.uid},"foreground":{"pid":root.principal.pid,"user_id":root.uid},"last_exit":null}));
            statuses.insert(block, json!({"records":[{"app":"pi","owner":{"pid":root.principal.pid},"state":"working"}]}));
            roots.push(root);
            children.push(child);
        }
        let paths = link::PairPaths {
            dial_listen: temp.path().join("a/out"),
            dial_target: temp.path().join("b/in"),
            reverse_listen: temp.path().join("b/out"),
            reverse_target: temp.path().join("a/in"),
        };
        let session = "session:00000000-0000-0000-0000-000000000001";
        let dial = "block:00000000-0000-0000-0000-000000000001";
        let listen = "block:00000000-0000-0000-0000-000000000002";
        let owner = "client:00000000-0000-0000-0000-000000000001";
        let mut model = json!({
            "status":{"pid":principal.principal.pid,"host_id":host,"instance_id":"instance","session_count":n,"api_revision":wire::API,
                "listeners":[{"endpoint":format!("unix://{}",path.display()),"transport":"unix","admission":"peer_credentials","primary":true,"addresses":[path]}]},
            "who":{"principal":{"kind":"peer","transport":"unix","uid":principal.uid}},
            "version":{"rex_version":wire::VERSION,"dirty":false,"api_revision":wire::API,"commit":"fd6318a2a8b1aeb29f554dc25d55aaaa8febbdb0"},
            "sessions":{"sessions":sessions},"pages":pages,"processes":processes,"statuses":statuses,
            "help":compatibility::help(),
            "peer":{"host_id":"other-host","instance_id":"peer-instance","pid":123,"api_revision":wire::API},
            "link":{"session":session,"dial_id":dial,"listen_id":listen,
                "forwards":{"forwards":[
                    {"session_id":session,"block_id":dial,"direction":"local","state":"active","client":owner,"listen":paths.dial_listen,"connect":paths.dial_target},
                    {"session_id":session,"block_id":listen,"direction":"remote","state":"active","client":owner,"listen":paths.reverse_listen,"connect":paths.reverse_target}]},
                "blocks":{"blocks":[
                    {"block_id":dial,"creator_name":"com.superlogical.tunnel","flavor":"com.superlogical.tunnel.dial","owner":owner},
                    {"block_id":listen,"creator_name":"com.superlogical.tunnel","flavor":"com.superlogical.tunnel.listen","owner":owner}]},
                "clients":{"clients":[{"client_id":owner,"connection_state":"connected"}]},
                "dial":{"flavor":"dial","target":paths.dial_target,"client_address":paths.dial_listen,"last_owner":owner},
                "listen":{"flavor":"listen","address":paths.reverse_listen,"client_target":paths.reverse_target,"last_owner":owner}}
        });
        configure(&mut model);
        let cli = temp.path().join("read-rex");
        fs::write(
            temp.path().join("model.json"),
            serde_json::to_vec(&model).unwrap(),
        )
        .unwrap();
        let model = Arc::new(Mutex::new(model));
        fs::write(&cli, r#"#!/usr/bin/python3
import json,sys,os
m=json.load(open(os.path.join(os.path.dirname(__file__),'model.json')))
a=sys.argv[6:]
linked=a[:1]==['-S']
if linked:a=a[2:]
if a[:2]==['hosts','list']:
 with open(os.path.join(os.path.dirname(__file__),'cli-reads'),'a') as f:f.write('registry\n')
 print(json.dumps({'warnings':[], 'hosts':[{'host':{'label':'owned-peer'},'held':False}]}));sys.exit()
if a[:2]==['hosts','check']:
 if m.get('pending_reach_error'):
  print('(status=504 code=timeout)',file=sys.stderr);sys.exit(3)
 with open(os.path.join(os.path.dirname(__file__),'cli-reads'),'a') as f:f.write('hosts check\n')
 print(json.dumps({'hosts':[{'label':'owned-peer','status':'reachable'}]}));sys.exit()
if a[:2]==['forward','ls']:
 with open(os.path.join(os.path.dirname(__file__),'cli-reads'),'a') as f:f.write(('linked:' if linked else 'local:')+'forward ls\n')
 print(json.dumps(m['link']['forwards']));sys.exit()
assert a[:2]==['api','call'],a
op=a[2]
p=json.load(sys.stdin)
with open(os.path.join(os.path.dirname(__file__),'cli-reads'),'a') as f:f.write(('linked:' if linked else 'local:')+'api:'+op+'\n')
if op=='server.status':
 if linked and m.get('pending_status_error'):
  print('(status=504 code=timeout)',file=sys.stderr);sys.exit(3)
 if linked and os.path.exists(os.path.join(os.path.dirname(__file__),'.linked-help-seen')) and m.get('closing_status_delay_ms'):
  open(os.path.join(os.path.dirname(__file__),'.linked-status-held'),'w').close()
  import time
  time.sleep(m['closing_status_delay_ms']/1000)
 r=m['peer'] if linked else m['status']
elif op=='server.whoami':r=m['who']
elif op=='server.version':r=m['version']
elif op=='help.all':
 if m.get('help_error'):
  code=m['help_error']
  print('(status=413 code='+code+')' if code=='too_large' else '(status=404 code='+code+')',file=sys.stderr)
  sys.exit(3)
 if m.get('help_delay_ms'):
  import time
  time.sleep(m['help_delay_ms']/1000)
 raw=m.get('peer_raw_help' if linked else 'raw_help')
 if raw is not None:
  print(raw);sys.exit()
 if linked:open(os.path.join(os.path.dirname(__file__),'.linked-help-seen'),'w').close()
 r=m.get('peer_help',m['help']) if linked else m['help']
 if linked and 'peer_after_help' in m:
  m['peer'],m['peer_help']=m.pop('peer_after_help')
  model=os.path.join(os.path.dirname(__file__),'model.json')
  with open(model+'.next','w') as f:json.dump(m,f)
  os.replace(model+'.next',model)
elif op=='session.list':r=m['sessions']
elif op=='session.list_blocks':
 if linked and 'pending_cleanup_blocks' in m:
  replies=m['pending_cleanup_blocks'];r=replies.pop(0) if len(replies)>1 else replies[0]
  model=os.path.join(os.path.dirname(__file__),'model.json')
  with open(model+'.next','w') as f:json.dump(m,f)
  os.replace(model+'.next',model)
  if r=='unavailable':
   print('(status=504 code=timeout)',file=sys.stderr);sys.exit(3)
 else:r=m['link']['blocks'] if p['session_id']==m['link']['session'] else m['pages'][p['session_id']]
elif op=='session.destroy':
 with open(os.path.join(os.path.dirname(__file__),'pending-destroy.json'),'w') as f:json.dump(p,f)
 m['sessions']['sessions']=[row for row in m['sessions']['sessions'] if row['session_id']!=p['session_id']]
 model=os.path.join(os.path.dirname(__file__),'model.json')
 with open(model+'.next','w') as f:json.dump(m,f)
 os.replace(model+'.next',model)
 r={} 
elif op=='client.list':r=m['link']['clients']
elif op=='com.superlogical.tunnel.info':r=m['link']['dial' if p['block_id']==m['link']['dial_id'] else 'listen']
elif op=='block.method':
 r=m['processes'][p['block_id']] if p['method']=='process' else m['statuses'][p['block_id']]
else:raise Exception(op)
print(json.dumps(r))
"#).unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
        // Use the production adapter path, rather than the legacy CLI-only
        // fixture constructor. Only discovery's executable is supplied here.
        let mut adapter = RexAdapter::new();
        adapter.cli = Arc::new(AsyncMutex::new(Some(Cli::fixture_at(cli))));
        adapter.pins = PinStorage::fixture_without_writer();
        adapter.bind_host(host.into()).unwrap();
        let (stop, mut stopped) = oneshot::channel();
        let mode = Arc::new(Mutex::new(""));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let connections = Arc::new(AtomicUsize::new(0));
        let entered = tokio::sync::watch::channel(0).0;
        let release = Arc::new(tokio::sync::Notify::new());
        let (server_mode, server_requests, server_connections, server_entered, server_release) = (
            mode.clone(),
            requests.clone(),
            connections.clone(),
            entered.clone(),
            release.clone(),
        );
        let frames = Arc::new(Mutex::new(Vec::new()));
        let server_frames = frames.clone();
        let reply_sent = tokio::sync::watch::channel(0).0;
        let server_reply_sent = reply_sent.clone();
        let active = tokio::sync::watch::channel(0).0;
        let server_active = active.clone();
        let server_model = model.clone();
        let (rebind, mut rebindings) =
            tokio::sync::mpsc::unbounded_channel::<(UnixListener, oneshot::Sender<()>)>();
        let server = tokio::spawn(async move {
            let mut peers = JoinSet::new();
            loop {
                tokio::select! {
                    _ = &mut stopped => break,
                    Some((replacement,ack)) = rebindings.recv() => {listener=replacement; let _=ack.send(());},
                    Some(result) = peers.join_next(), if !peers.is_empty() => { result.unwrap(); },
                    result = listener.accept() => {
                        let (stream, _) = result.unwrap();
                        let model = server_model.clone();
                        let frames = server_frames.clone();
                        let mode=server_mode.clone();
                        let requests=server_requests.clone();
                        let entered=server_entered.clone();
                        let release=server_release.clone();
                        let reply_sent=server_reply_sent.clone();
                        server_connections.fetch_add(1,Ordering::SeqCst);
                        server_active.send_modify(|n| *n += 1);
                        let active_peer = ActivePeer(server_active.clone());
                        peers.spawn(async move {
                            let _active_peer = active_peer;
                            let Ok(mut ws) = accept_hdr_async(stream, |_: &tokio_tungstenite::tungstenite::handshake::server::Request, mut reply: tokio_tungstenite::tungstenite::handshake::server::Response| {
                                reply.headers_mut().insert("Sec-WebSocket-Protocol", "rex.control.v1".parse().unwrap());
                                Ok(reply)
                            }).await else { return; };
                            let Some(Ok(hello)) = ws.next().await else { return; };
                            let hello: Value = serde_json::from_str(hello.to_text().unwrap()).unwrap();
                            assert_eq!(hello["type"], "hello");
                            assert_eq!(hello["api_revision"], wire::API);
                            assert_eq!(hello["api_min_revision"], wire::API);
                            if *mode.lock().unwrap() == "welcome-held" {
                                entered.send_modify(|n|*n+=1); release.notified().await;
                            }
                            if model.lock().unwrap()["welcome_policy"] == true {
                                ws.send(Message::Close(Some(tokio_tungstenite::tungstenite::protocol::CloseFrame {
                                    code:tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Policy,
                                    reason:"event backlog".into(),
                                }))).await.unwrap();
                                return;
                            }
                            let revision = model.lock().unwrap()["welcome_revision"].as_u64().unwrap_or(wire::API);
                            ws.send(Message::Text(json!({"type":"welcome","protocol":"rex.control.v1","api_revision":revision,"limits":{"max_message_bytes":1048576}}).to_string().into())).await.unwrap();
                            let mut session_reads=0;
                            let mut status_reads=0;
                            let mut scoped=false;
                            let mut pasted=false;
                            let mut enter_edges=0;
                            let mut missing_process_reads=0;
                            let mut help_seen=false;
                            while let Some(Ok(Message::Text(text))) = ws.next().await {
                                let frame: Value = serde_json::from_str(&text).unwrap();
                                frames.lock().unwrap().push(frame.clone());
                                let p = &frame["payload"];
                                let method=frame["method"].as_str().unwrap();
                                requests.lock().unwrap().push(method.to_owned());
                                if method=="help.all" {
                                    help_seen=true;
                                    let raw=model.lock().unwrap()["raw_help"].as_str().map(str::to_owned);
                                    let raw_frame=model.lock().unwrap()["raw_help_frame"].as_str().map(str::to_owned);
                                    if let Some(raw)=raw_frame.or_else(|| raw.map(|value| format!("{{\"type\":\"response\",\"id\":{},\"payload\":{value}}}",frame["id"]))) {
                                        if ws.send(Message::Text(raw.replace("$ID",&frame["id"].to_string()).into())).await.is_err() {break;}
                                        continue;
                                    }
                                    let delay=model.lock().unwrap()["help_delay_ms"].as_u64();
                                    if let Some(delay)=delay {
                                        entered.send_modify(|n| *n += 1);
                                        tokio::time::sleep(Duration::from_millis(delay)).await;
                                    }
                                    let error=model.lock().unwrap()["help_error"].as_str().map(str::to_owned);
                                    if let Some(code)=error {
                                        ws.send(Message::Text(json!({"type":"response","id":frame["id"],
                                            "error":{"code":code,"status":if code=="too_large" {413} else {404},
                                                "message":"private help failure"}}).to_string().into())).await.unwrap();
                                        continue;
                                    }
                                }
                                if method=="session.attach_all" {
                                    if p != &json!({"event_scope":"session"}) {
                                        ws.send(Message::Text(json!({"type":"response","id":frame["id"],"error":{"code":"conflict","message":"event_scope must be session"}}).to_string().into())).await.unwrap();
                                        continue;
                                    }
                                    scoped=true;
                                }
                                if matches!(method,"session.list_blocks" | "block.method" | "com.superlogical.tunnel.info") && !scoped {
                                    ws.send(Message::Text(json!({"type":"response","id":frame["id"],"error":{"code":"conflict","message":"session method requires connection scope"}}).to_string().into())).await.unwrap();
                                    continue;
                                }
                                let fault=*mode.lock().unwrap();
                                if method=="block.method" && p["block_id"]=="block:b1" {
                                    if p["method"]=="process" { missing_process_reads+=1; }
                                    let missing=match fault {
                                        "who-closed-root" => p["method"]=="process" && missing_process_reads==1,
                                        "who-closed-status" => p["method"]=="program_status",
                                        "who-closed-recheck" => p["method"]=="process" && missing_process_reads==2,
                                        _ => false,
                                    };
                                    if missing {
                                        ws.send(Message::Text(json!({"type":"response","id":frame["id"],"error":{"code":"not_found","status":404,"message":"private owned terminal has closed"}}).to_string().into())).await.unwrap();
                                        continue;
                                    }
                                }
                                if method=="block.event" {
                                    if p["event"]["type"]=="paste" {pasted=true;}
                                    if p["event"]["type"]=="key" {enter_edges+=1;}
                                }
                                let held_status=method=="block.method" && p["method"]=="program_status"
                                    && (fault=="source-status-held" || (pasted
                                    && ((fault=="final-status-held" && enter_edges==2)
                                    || (fault=="pre-enter-status-held" && enter_edges==0))));
                                if held_status {entered.send_modify(|n|*n+=1);release.notified().await;}
                                if method=="server.status" {
                                    status_reads+=1;
                                    if help_seen {
                                        let delay=model.lock().unwrap()["closing_status_delay_ms"].as_u64();
                                        if let Some(delay)=delay {
                                            entered.send_modify(|n| *n += 1);
                                            tokio::time::sleep(Duration::from_millis(delay)).await;
                                        }
                                    }
                                }
                                if (method=="server.version" && fault=="version-held") || (method=="session.attach_all" && fault=="attach-held") {
                                    entered.send_modify(|n|*n+=1); release.notified().await;
                                }
                                if method=="session.attach_all" && fault=="attach-closed" { break; }
                                if method=="block.method" && p["method"]=="program_status" && fault=="program-closed" { break; }
                                if method=="session.list" {
                                    session_reads+=1;
                                    match fault {
                                        "bad-json" | "oversize" => {
                                            let bytes=if fault=="bad-json" { "{".to_owned() } else { "x".repeat(crate::core::MAX_REQUEST_BYTES+1) };
                                            let _=ws.send(Message::Text(bytes.into())).await;
                                            break;
                                        },
                                        "closed" => break,
                                        "held" => { entered.send_modify(|n|*n+=1); release.notified().await; },
                                        _=>{},
                                    }
                                }
                                let model=model.lock().unwrap().clone();
                                let mut value = match method {
                                    "server.status" => model["status"].clone(),
                                    "server.whoami" => model["who"].clone(),
                                    "server.version" => model["version"].clone(),
                                    "help.all" => model["help"].clone(),
                                    "session.list" => model["sessions"].clone(),
                                    "session.list_blocks" if p["session_id"] == model["link"]["session"] => model["link"]["blocks"].clone(),
                                    "session.list_blocks" => model["pages"][p["session_id"].as_str().unwrap()].clone(),
                                    "client.list" => model["link"]["clients"].clone(),
                                    "com.superlogical.tunnel.info" => model["link"][if p["block_id"] == model["link"]["dial_id"] { "dial" } else { "listen" }].clone(),
                                    "session.attach_all" => json!({}),
                                    "block.method" => match p["method"].as_str().unwrap() {
                                        "process" => model["processes"][p["block_id"].as_str().unwrap()].clone(),
                                        "program_status" => model["statuses"][p["block_id"].as_str().unwrap()].clone(),
                                        "modes" => json!({"modes":[{"name":"bracketed_paste","number":2004,"set":true}]}),
                                        other => panic!("unexpected read {other}"),
                                    },
                                    "block.event" => json!({}),
                                    other => panic!("unexpected RPC {other}"),
                                };
                                if method=="session.list" && fault=="catalog-flap" && session_reads==2 {
                                    value["sessions"][0]["label"]="changed".into();
                                }
                                if method=="block.method" && p["method"]=="program_status" && fault=="claude" {
                                    value["records"][0]["app"]="claude".into();
                                }
                                if method=="server.version" && fault=="unsupported" {
                                    value["api_min_revision"]=32.into();
                                    value["api_revision"]=57.into();
                                }
                                if method=="server.status" && fault=="opening-status-flap" && status_reads==3 {
                                    value["session_count"]=999.into();
                                }
                                if method=="server.status" && fault=="opening-instance" {
                                    value["instance_id"]="changed-instance".into();
                                }
                                if ws.send(Message::Text(json!({"type":"response","id":frame["id"],"payload":value}).to_string().into())).await.is_err() { break; }
                                if held_status {reply_sent.send_modify(|n|*n+=1);}
                            }
                        });
                    }
                }
            }
            peers.abort_all();
            while peers.join_next().await.is_some() {}
        });
        if warm {
            adapter.startup().await.unwrap();
        }
        fs::write(temp.path().join("cli-reads"), "").unwrap();
        requests.lock().unwrap().clear();
        connections.store(0, Ordering::SeqCst);
        Self {
            temp,
            adapter,
            children,
            roots,
            stop,
            rebind,
            server,
            paths,
            mode,
            requests,
            connections,
            entered,
            release,
            model,
            frames,
            active,
            reply_sent,
        }
    }

    async fn drain(&self) {
        let mut active = self.active.subscribe();
        timeout_at(RexAdapter::deadline(), active.wait_for(|n| *n == 0))
            .await
            .unwrap()
            .unwrap();
    }

    fn publish_model(&self) {
        fs::write(
            self.temp.path().join("model.json"),
            serde_json::to_vec(&*self.model.lock().unwrap()).unwrap(),
        )
        .unwrap();
    }

    fn cli_reads(&self) -> String {
        fs::read_to_string(self.temp.path().join("cli-reads")).unwrap()
    }

    pub(crate) async fn close(mut self) {
        self.stop.send(()).unwrap();
        self.server.await.unwrap();
        for child in &mut self.children {
            child.kill().await.unwrap();
        }
    }
}

#[tokio::test]
async fn rex_read_cost_established_read_failure_is_never_retried_or_rediscovered() {
    for fault in ["bad-json", "closed", "oversize"] {
        let fixture = Fixture::new(1).await;
        *fixture.mode.lock().unwrap() = fault;
        let error = fixture
            .adapter
            .inventory(RexAdapter::deadline())
            .await
            .unwrap_err();
        assert_eq!(error.code, "backend_unavailable");
        assert_eq!(
            error.context.as_ref().unwrap()["rex_operation"],
            "session.list"
        );
        assert_eq!(error.context.as_ref().unwrap()["rex_scope"], "local");
        assert!(fixture.cli_reads().is_empty());
        assert_eq!(fixture.connections.load(Ordering::SeqCst), 1);
        let requests = fixture.requests.lock().unwrap().clone();
        assert_eq!(
            requests
                .iter()
                .filter(|method| *method == "session.list")
                .count(),
            1
        );
        assert!(!requests.iter().any(|method| method == "block.event"));
        fixture.close().await;
    }
}

#[tokio::test]
async fn rex_read_cost_unsupported_open_is_not_a_locator_retry() {
    let fixture = Fixture::new(1).await;
    *fixture.mode.lock().unwrap() = "unsupported";
    let error = fixture
        .adapter
        .inventory(RexAdapter::deadline())
        .await
        .unwrap_err();
    assert_eq!(error.code, "backend_unsupported");
    assert!(fixture.cli_reads().is_empty());
    assert_eq!(fixture.connections.load(Ordering::SeqCst), 1);
    assert_eq!(*fixture.requests.lock().unwrap(), ["server.version"]);
    fixture.close().await;
}

#[tokio::test]
async fn rex_read_cost_changed_second_catalog_still_refuses() {
    let fixture = Fixture::new(1).await;
    *fixture.mode.lock().unwrap() = "catalog-flap";
    let error = fixture
        .adapter
        .inventory(RexAdapter::deadline())
        .await
        .unwrap_err();
    assert_eq!(error.code, "backend_unavailable");
    assert!(error.message.contains("inventory changed"));
    assert!(fixture.cli_reads().is_empty());
    assert_eq!(
        fixture
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|method| *method == "session.list")
            .count(),
        2
    );
    fixture.close().await;
}

#[tokio::test]
async fn rex_read_cost_status_is_live_in_each_new_phase() {
    let fixture = Fixture::new(1).await;
    let pi = fixture_read_sender(fixture.adapter.clone(), fixture.roots[0])
        .await
        .unwrap();
    assert_eq!(pi.party().agent.as_deref(), Some("pi"));
    *fixture.mode.lock().unwrap() = "claude";
    let claude = fixture_read_sender(fixture.adapter.clone(), fixture.roots[0])
        .await
        .unwrap();
    assert_eq!(claude.party().agent.as_deref(), Some("claude"));
    assert!(fixture.cli_reads().is_empty());
    assert_eq!(fixture.connections.load(Ordering::SeqCst), 2);
    fixture.close().await;
}

#[tokio::test]
async fn rex_read_cost_unavailable_locator_has_only_one_cli_rediscovery() {
    let fixture = Fixture::new(1).await;
    fs::remove_file(fixture.temp.path().join("rex.sock")).unwrap();
    let error = fixture
        .adapter
        .inventory(RexAdapter::deadline())
        .await
        .unwrap_err();
    assert_eq!(error.code, "backend_unavailable");
    assert_eq!(
        error.context.as_ref().unwrap()["rex_operation"],
        "control.open"
    );
    assert_eq!(error.context.as_ref().unwrap()["rex_scope"], "local");
    let calls = fixture.cli_reads();
    assert_eq!(calls.lines().count(), 4, "{calls}");
    assert_eq!(
        calls
            .lines()
            .filter(|line| *line == "local:api:server.status")
            .count(),
        2
    );
    assert_eq!(fixture.connections.load(Ordering::SeqCst), 0);
    fixture.close().await;
}

#[tokio::test]
async fn rex_read_cost_original_deadline_bounds_a_stalled_rpc() {
    let fixture = Fixture::new(1).await;
    *fixture.mode.lock().unwrap() = "held";
    let mut entered = fixture.entered.subscribe();
    let adapter = fixture.adapter.clone();
    let deadline = RexAdapter::deadline();
    let mut read = tokio::spawn(async move { adapter.inventory(deadline).await });
    tokio::select! {
        result=&mut read => panic!("read finished without reaching the held RPC: {result:?}"),
        _=async { while *entered.borrow()==0 { entered.changed().await.unwrap(); } } => {},
    }
    tokio::time::pause();
    tokio::time::advance(
        deadline.saturating_duration_since(Instant::now()) + Duration::from_millis(1),
    )
    .await;
    let error = read.await.unwrap().unwrap_err();
    tokio::time::resume();
    assert_eq!(error.code, "backend_unavailable");
    assert_eq!(
        error.context.as_ref().unwrap()["rex_operation"],
        "session.list"
    );
    assert_eq!(error.context.as_ref().unwrap()["rex_scope"], "local");
    assert!(fixture.cli_reads().is_empty());
    assert_eq!(fixture.connections.load(Ordering::SeqCst), 1);
    fixture.close().await;
}

#[tokio::test]
async fn rex_read_cost_concurrent_calls_have_independent_phase_connections() {
    let fixture = Fixture::new(1).await;
    *fixture.mode.lock().unwrap() = "held";
    let mut entered = fixture.entered.subscribe();
    let adapter = fixture.adapter.clone();
    let mut left = tokio::spawn(async move { adapter.inventory(RexAdapter::deadline()).await });
    let adapter = fixture.adapter.clone();
    let mut right = tokio::spawn(async move { adapter.inventory(RexAdapter::deadline()).await });
    tokio::select! {
        result=&mut left => panic!("first phase was not independently held: {result:?}"),
        result=&mut right => panic!("second phase was not independently held: {result:?}"),
        _=async { while *entered.borrow()<2 { entered.changed().await.unwrap(); } } => {},
    }
    *fixture.mode.lock().unwrap() = "";
    fixture.release.notify_waiters();
    left.await.unwrap().unwrap();
    right.await.unwrap().unwrap();
    assert_eq!(fixture.connections.load(Ordering::SeqCst), 2);
    assert!(fixture.cli_reads().is_empty());
    fixture.close().await;
}

#[tokio::test]
async fn rex_read_cost_link_readback_has_no_local_api_spawns_in_both_directions() {
    for holder in [true, false] {
        let fixture = Fixture::new(1).await;
        let side = if holder {
            link::LinkSide::Holder {
                label: "owned-peer",
                owned_session: "session:00000000-0000-0000-0000-000000000001",
            }
        } else {
            link::LinkSide::Attached
        };
        fixture
            .adapter
            .inspect_link(side, &fixture.paths, RexAdapter::deadline(), None)
            .await
            .unwrap();
        let reads = fixture.cli_reads();
        assert_eq!(fixture.connections.load(Ordering::SeqCst), 1);
        fixture.close().await;
        assert!(
            !reads.lines().any(|line| line.starts_with("local:api:")),
            "local API spawns remain in holder={holder}:\n{reads}"
        );
        assert_eq!(
            reads
                .lines()
                .filter(|line| *line == "local:forward ls")
                .count(),
            if holder { 0 } else { 2 }
        );
        assert_eq!(
            reads.lines().any(|line| line.starts_with("linked:api:")),
            holder
        );
    }
}

#[tokio::test]
async fn rex_read_cost_whoami_has_zero_warm_cli_spawns_at_1_6_15_endpoints() {
    for n in [1, 6, 15] {
        let fixture = Fixture::new(n).await;
        let sender = fixture_read_sender(fixture.adapter.clone(), fixture.roots[0])
            .await
            .unwrap();
        assert_eq!(sender.party().agent.as_deref(), Some("pi"));
        assert_eq!(fixture.connections.load(Ordering::SeqCst), 1);
        let reads = fixture.cli_reads();
        fixture.close().await;
        assert!(
            reads.is_empty(),
            "warm Whoami at {n} endpoints spawned Rex:\n{reads}"
        );
    }
}

struct Allowed;
impl InputPolicy for Allowed {
    fn status_unavailable(&self) {
        panic!("status unavailable");
    }
    async fn before_paste(&self, _: Option<ProgramStatus>) -> Result<InputEffect, SendError> {
        Ok(InputEffect::default())
    }
}

struct InputScopePolicy(tokio::sync::watch::Receiver<usize>);
impl InputPolicy for InputScopePolicy {
    fn status_unavailable(&self) {
        panic!("status unavailable");
    }
    async fn before_paste(&self, _: Option<ProgramStatus>) -> Result<InputEffect, SendError> {
        assert!(
            *self.0.borrow() > 0,
            "local input-control reads must keep background probes suppressed"
        );
        Ok(InputEffect::default())
    }
}

#[tokio::test]
async fn rex_read_cost_input_control_keeps_foreground_guard_until_completion() {
    let fixture = Fixture::new(1).await;
    let sender = fixture_read_sender(fixture.adapter.clone(), fixture.roots[0])
        .await
        .unwrap();
    let target = fixture.adapter.resolve_local("block:b0").await.unwrap();
    let policy = InputScopePolicy(fixture.adapter.foreground.subscribe());
    let outcome = fixture
        .adapter
        .attempt(
            Some(&sender),
            &target,
            "owned input phase".into(),
            &policy,
            Instant::now() + Duration::from_secs(5),
        )
        .await;
    assert!(matches!(outcome, InputResult::Accepted(_)));
    assert_eq!(*fixture.adapter.foreground.borrow(), 0);
    fixture.close().await;
}

#[tokio::test]
async fn rex_read_cost_local_submit_has_zero_warm_cli_spawns_at_1_6_15_endpoints() {
    for n in [1, 6, 15] {
        let fixture = Fixture::new(n).await;
        let sender = fixture_read_sender(fixture.adapter.clone(), fixture.roots[0])
            .await
            .unwrap();
        let target = fixture.adapter.resolve_local("block:b0").await.unwrap();
        let result = fixture
            .adapter
            .attempt(
                Some(&sender),
                &target,
                "owned count control".into(),
                &Allowed,
                Instant::now() + Duration::from_secs(5),
            )
            .await;
        assert!(
            matches!(result, InputResult::Accepted(_)),
            "local input did not finish"
        );
        assert_eq!(fixture.connections.load(Ordering::SeqCst), 4);
        assert_eq!(
            fixture
                .requests
                .lock()
                .unwrap()
                .iter()
                .filter(|method| *method == "block.event")
                .count(),
            3
        );
        let reads = fixture.cli_reads();
        fixture.close().await;
        assert!(
            reads.is_empty(),
            "warm Submit at {n} endpoints spawned Rex:\n{reads}"
        );
    }
}

#[tokio::test]
async fn rex_read_cost_catalog_scope_precedes_session_block_pages() {
    let fixture = Fixture::new(2).await;
    let (_, catalog) = fixture
        .adapter
        .inventory(RexAdapter::deadline())
        .await
        .unwrap();
    assert_eq!(catalog.routes().len(), 2);
    let methods = fixture.requests.lock().unwrap().clone();
    let scope = methods
        .iter()
        .position(|method| method == "session.attach_all")
        .unwrap();
    let first_page = methods
        .iter()
        .position(|method| method == "session.list_blocks")
        .unwrap();
    assert!(scope < first_page);
    assert_eq!(
        methods
            .iter()
            .filter(|method| *method == "session.attach_all")
            .count(),
        1
    );
    assert!(!methods
        .iter()
        .any(|method| matches!(method.as_str(), "session.attach" | "session.own_block")));
    assert!(fixture.cli_reads().is_empty());
    fixture.close().await;
}

#[tokio::test]
async fn who_f2_owned_control_keeps_other_routes_usable_without_replay() {
    for (mode, expected_reads) in [
        ("who-closed-root", vec!["process"]),
        ("who-closed-status", vec!["process", "program_status"]),
        (
            "who-closed-recheck",
            vec!["process", "program_status", "process"],
        ),
    ] {
        let fixture = Fixture::new(2).await;
        *fixture.mode.lock().unwrap() = mode;
        let result = fixture.adapter.topology().await;
        let calls = fixture
            .frames
            .lock()
            .unwrap()
            .iter()
            .filter(|f| f["method"] == "block.method" && f["payload"]["block_id"] == "block:b1")
            .map(|f| f["payload"]["method"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        let connections = fixture.connections.load(Ordering::SeqCst);
        let cli = fixture.cli_reads();
        fixture.close().await;
        let roster = serde_json::to_value(
            result.expect("a correlated missing block must not poison the read connection"),
        )
        .unwrap();
        assert_eq!(roster["participants"].as_array().unwrap().len(), 1);
        assert_eq!(roster["participants"][0]["endpoint"], "block:b0");
        assert_eq!(
            roster["unavailable"],
            json!([{"endpoint":"block:b1","pane":"host/rex/block:b1","reason":"closed"}])
        );
        assert_eq!(calls, expected_reads);
        assert_eq!(connections, 1);
        assert!(cli.is_empty(), "no rediscovery or CLI read fallback: {cli}");
    }
}

mod metadata;
mod transcripts;

mod cwd_fallback;

mod pane_label;
