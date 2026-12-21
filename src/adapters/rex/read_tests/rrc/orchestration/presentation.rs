use super::*;
use crate::{
    adapters::LocalBackend,
    bridge::{
        addressing::{self, Address, Candidate, Qualifier},
        channel::{Announcement, Context, OriginExchange},
    },
    core::{
        header_config::{HeaderConfig, HeaderField},
        message::SendCommand,
        presentation::{canonical, roster_section, Roster},
        request_id::RequestId,
    },
    service::{presentation_cache::PresentationCache, Engine},
    store::{
        history::{inbox, present_peer_targets, thread},
        writer::{OriginAdmission, OriginDraft, Writer, WriterTask},
        StoreIdentity,
    },
};
use sqlx::Connection;
use std::collections::HashSet;

const NAMES: [&str; 2] = ["void", "macmini"];
const HOSTS: [&str; 2] = ["void-host", "mac-host"];
const LABELS: [&str; 2] = ["sysadmin", "reviewer"];
const BLOCK: &str = "block:00000000-0000-0000-0000-000000000010";

struct Pair {
    fixtures: [Fixture; 2],
    engines: [Engine<RexAdapter>; 2],
    writers: [WriterTask; 2],
    contexts: [Context; 2],
    announcement: Announcement,
    display: [PresentationCache; 2],
}

impl Pair {
    async fn boot() -> Self {
        let fixtures = [
            Fixture::configured(2, HOSTS[0], true).await,
            Fixture::configured(2, HOSTS[1], true).await,
        ];
        let (holder, holder_writer, holder_store) = Self::side(&fixtures[0], 0).await;
        let (attached, attached_writer, attached_store) = Self::side(&fixtures[1], 1).await;
        let mut contexts = Vec::new();
        for (i, store) in [(0, holder_store), (1, attached_store)] {
            let fixture = &fixtures[i];
            set_label(fixture, 0, LABELS[i]);
            fixture.model.lock().unwrap()["peer"]["host_id"] = HOSTS[1 - i].into();
            fixture.model.lock().unwrap()["peer"]["instance_id"] = "instance".into();
            fixture.publish_model();
            let side = if i == 0 {
                link::LinkSide::Holder {
                    label: "owned-peer",
                    owned_session: "session:00000000-0000-0000-0000-000000000001",
                }
            } else {
                link::LinkSide::Attached
            };
            let facts = fixture
                .adapter
                .inspect_link(side, &fixture.paths, RexAdapter::deadline(), None)
                .await
                .unwrap();
            contexts.push(Context::checked(&facts, &store, NAMES[1 - i]).unwrap());
        }
        let contexts: [Context; 2] = contexts.try_into().unwrap();
        let (_carrier, dial, receive) = link::fixture_pair(contexts[0].carrier.clone()).await;
        let deadline = RexAdapter::deadline();
        let ((), announcement) = tokio::join!(
            async {
                drop(
                    OriginExchange::open(dial, contexts[0].clone(), None, deadline)
                        .await
                        .unwrap(),
                )
            },
            Box::pin(attached.serve_peer(receive, contexts[1].clone(), deadline)),
        );
        Self {
            fixtures,
            engines: [holder, attached],
            writers: [holder_writer, attached_writer],
            contexts,
            announcement: announcement.unwrap(),
            display: Default::default(),
        }
    }

    async fn side(fixture: &Fixture, i: usize) -> (Engine<RexAdapter>, WriterTask, StoreIdentity) {
        let store = StoreIdentity {
            backend_host_id: HOSTS[i].into(),
            zynk_instance_id: NAMES[i].into(),
        };
        let (writer, task) = Writer::start(
            &fixture.temp.path().join("messages.db"),
            store.clone(),
            "rrc".into(),
        )
        .await
        .unwrap();
        let mut header = HeaderConfig::default();
        header.fields.push(HeaderField::Reply);
        let engine = Engine::new(writer, Arc::new(fixture.adapter.clone()), header)
            .with_peer_label(Some(NAMES[1 - i].into()));
        (engine, task, store)
    }

    async fn exchange<T>(
        &self,
        from: usize,
        action: impl AsyncFnOnce(OriginExchange, Instant) -> Result<T, SendError>,
    ) -> Result<T, SendError> {
        let (_carrier, dial, receive) =
            link::fixture_pair(self.contexts[from].carrier.clone()).await;
        let deadline = Instant::now() + Duration::from_secs(5);
        let (outcome, served) = tokio::join!(
            async {
                let exchange = OriginExchange::open(
                    dial,
                    self.contexts[from].clone(),
                    (from == 1).then_some(&self.announcement),
                    deadline,
                )
                .await?;
                action(exchange, deadline).await
            },
            Box::pin(self.engines[1 - from].serve_peer_observed(
                receive,
                self.contexts[1 - from].clone(),
                deadline,
                {
                    let observed = self.display[1 - from].observe();
                    |announcement| {
                        observed.checked_with(announcement.scope(), announcement.carrier(), |_| {})
                    }
                },
            )),
        );
        if outcome.is_ok() {
            assert!(served.is_ok(), "{served:?}");
        }
        outcome
    }

    async fn roster(
        &self,
        from: usize,
        blocks: Option<Vec<String>>,
    ) -> Result<(String, Roster), SendError> {
        self.exchange(from, async move |exchange, deadline| {
            exchange.roster(blocks, deadline).await
        })
        .await
    }

    async fn token_from_roster(&self, from: usize) -> String {
        let (host, roster) = self.roster(from, None).await.unwrap();
        let name = NAMES[1 - from];
        let labels = self.fixtures[from]
            .adapter
            .history_pane_labels(true, RexAdapter::deadline())
            .await
            .unwrap();
        let remote = roster_section(name, &host, &roster, |pane| {
            pane.remote_token(&host, name, |token| !labels.shadows.contains(token))
        });
        let address = canonical(HOSTS[1 - from], BLOCK);
        let rows = remote["panes"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        let pane = rows.iter().find(|row| row["address"] == address).unwrap();
        assert_eq!(pane["host"], HOSTS[1 - from]);
        assert_eq!(pane["kind"], "pi");
        let token = pane["pane"].as_str().unwrap();
        assert_eq!(token, format!("{name}::000010"));
        token.into()
    }

    async fn send(&self, from: usize, raw: &str, command: SendCommand, body: &str) -> Value {
        let result = self.attempt(from, raw, command, body).await.unwrap();
        assert_eq!(result["delivery_status"], "submitted", "{result}");
        assert_eq!(result["to"]["pane"], canonical(HOSTS[1 - from], BLOCK));
        result
    }

    async fn attempt(
        &self,
        from: usize,
        raw: &str,
        command: SendCommand,
        body: &str,
    ) -> Result<Value, SendError> {
        let selector = self.named_selector(from, raw).await;
        let source = fixture_read_sender(
            self.fixtures[from].adapter.clone(),
            self.fixtures[from].roots[0],
        )
        .await
        .unwrap();
        let engine = &self.engines[from];
        let mut input = submission(&engine.writer);
        input.command = command;
        input.body = body.into();
        let request = input.request_id.clone();
        let OriginAdmission::New(prepared) = engine
            .writer
            .prepare_origin(OriginDraft {
                source,
                selector: raw.into(),
                input,
            })
            .await
            .unwrap()
        else {
            panic!("expected a new request")
        };
        let result = self
            .exchange(from, async |exchange, deadline| {
                let resolved = exchange.resolve(selector.into(), deadline).await?;
                Ok(engine
                    .submit_prepared_exchange(prepared, resolved)
                    .await
                    .unwrap())
            })
            .await?;
        assert_eq!(result["request_id"], request.as_str());
        Ok(result)
    }

    async fn named_selector<'a>(&self, from: usize, raw: &'a str) -> &'a str {
        let address = addressing::parse(raw, HOSTS[from]).unwrap();
        let Address::Remote {
            qualifier: Qualifier::Name(name),
            selector,
        } = address
        else {
            panic!("expected a named token in {raw}")
        };
        assert_eq!(name, NAMES[1 - from]);
        let candidates = [Candidate {
            host_id: HOSTS[1 - from].into(),
            peer_instance: NAMES[1 - from].into(),
            registered_label: (from == 0).then(|| "owned-peer".into()),
            value: (),
        }];
        addressing::select_channel(Qualifier::Name(name), from == 0, true, &candidates).unwrap();
        let literal = self.fixtures[from]
            .adapter
            .literal_addresses(raw)
            .await
            .unwrap();
        addressing::check_literal_collision(address, &literal).unwrap();
        selector
    }

    fn pastes(&self, at: usize) -> Vec<String> {
        self.fixtures[at]
            .frames
            .lock()
            .unwrap()
            .iter()
            .filter(|frame| frame["payload"]["event"]["type"] == "paste")
            .filter_map(|frame| frame["payload"]["event"]["payload"]["text"].as_str())
            .map(str::to_owned)
            .collect()
    }

    async fn check_history(&self, here: usize, conv: &str, expected_party: &str) {
        let host = HOSTS[1 - here];
        let db = self.fixtures[here].temp.path().join("messages.db");
        let mut reader = crate::store::db::open_query_readonly_at(&db).await.unwrap();
        let mut thread = thread(&mut reader, "rrc", conv).await.unwrap();
        let mut inbox = inbox(&mut reader, "rrc", Some("pi"), None, 8)
            .await
            .unwrap();
        for messages in [&mut thread.messages, &mut inbox.messages] {
            let messages = messages.as_mut().unwrap();
            let prior = serde_json::to_value(&*messages).unwrap();
            assert!(prior.as_array().unwrap().iter().any(|row| {
                ["from_target", "to_target"]
                    .iter()
                    .any(|party| row[*party]["address"] == canonical(host, BLOCK))
            }));
            self.display[here]
                .view(host, |view| {
                    assert!(
                        view.hint(BLOCK).is_some(),
                        "history requires an authenticated Submit hint"
                    );
                    present_peer_targets(
                        messages,
                        host,
                        NAMES[1 - here],
                        &HashSet::new(),
                        |block| {
                            let label = view.hint(block).and_then(|pane| pane.label.as_deref());
                            (label, view.known_suffix(block))
                        },
                    );
                })
                .unwrap();
        }
        assert!(
            thread.to_human().contains(expected_party),
            "{}",
            thread.to_human()
        );
        assert!(
            inbox.to_human().contains(expected_party),
            "{}",
            inbox.to_human()
        );
        reader.close().await.unwrap();
    }

    async fn check_reply_chain(&self, here: usize, sent: &Value, replied: &Value) -> String {
        let db = self.fixtures[here].temp.path().join("messages.db");
        let mut reader = crate::store::db::open_query_readonly_at(&db).await.unwrap();
        let sent_id = sent["message_id"].as_str().unwrap();
        let reply_id = replied["message_id"].as_str().unwrap();
        let (conversation, sent_hash): (String, String) =
            sqlx::query_as("SELECT conversation_id,body_hash FROM messages WHERE id=?")
                .bind(sent_id)
                .fetch_one(&mut reader)
                .await
                .unwrap();
        let (reply_conversation, parent, reply_hash): (String, String, String) = sqlx::query_as(
            "SELECT conversation_id,derived_parent_id,body_hash FROM messages WHERE id=?",
        )
        .bind(reply_id)
        .fetch_one(&mut reader)
        .await
        .unwrap();
        assert_eq!(conversation, reply_conversation);
        assert_eq!(parent, sent_id);
        assert_eq!(sent_hash, sent["body_hash"].as_str().unwrap());
        assert_eq!(reply_hash, replied["body_hash"].as_str().unwrap());
        reader.close().await.unwrap();
        conversation
    }

    async fn close(self) {
        drop(self.engines);
        for writer in self.writers {
            writer.join().await.unwrap();
        }
        for fixture in self.fixtures {
            fixture.close().await;
        }
    }
}

fn set_label(fixture: &Fixture, index: usize, label: &str) {
    let mut model = fixture.model.lock().unwrap();
    let page = format!("session:00000000-0000-0000-0000-{:012}", index + 10);
    model["pages"][page]["blocks"][0]["label"] = label.into();
    drop(model);
    fixture.publish_model();
}

#[tokio::test]
async fn presentation_d5_e2_both_roles_submit_tokens_from_the_roster_and_reply_header() {
    let pair = Box::pin(Pair::boot()).await;
    for from in [0, 1] {
        let to = 1 - from;
        let token = pair.token_from_roster(from).await;
        let body = format!("body from {}", NAMES[from]);
        let sent = pair.send(from, &token, SendCommand::ZynkSend, &body).await;
        let paste = pair.pastes(to).pop().unwrap();
        let short = format!("{}::000010", NAMES[from]);
        let party = format!("pi {} ({short})", LABELS[from]);
        assert!(paste.contains(&format!("from:  {party}")), "{paste}");
        assert!(
            paste.contains(&format!("to:    pi {} (000010)", LABELS[to])),
            "{paste}"
        );
        assert!(
            paste.starts_with(&format!("╭─ zynk · {} → {} ─", NAMES[from], NAMES[to])),
            "{paste}"
        );
        assert!(paste.ends_with(&body));
        let reply = paste
            .lines()
            .find_map(|line| line.split_once("reply: zynk reply "))
            .and_then(|(_, rest)| rest.split_whitespace().next())
            .unwrap();
        assert_eq!(reply, short);
        let replied = pair
            .send(to, reply, SendCommand::ZynkReply, "copied header reply")
            .await;
        let origin_conversation = pair.check_reply_chain(from, &sent, &replied).await;
        let reply_conversation = pair.check_reply_chain(to, &sent, &replied).await;
        assert_eq!(sent["conversation_id"], origin_conversation);
        assert_eq!(replied["conversation_id"], reply_conversation);
        pair.check_history(to, &reply_conversation, &party).await;
    }
    for from in [0, 1] {
        set_label(&pair.fixtures[from], 0, "shell");
        let token = pair.token_from_roster(from).await;
        pair.send(from, &token, SendCommand::ZynkSend, "unlabeled party")
            .await;
        let paste = pair.pastes(1 - from).pop().unwrap();
        assert!(
            paste.contains(&format!("from:  pi {}::000010", NAMES[from])),
            "{paste}"
        );
    }
    for at in [0, 1] {
        assert_eq!(pair.pastes(at).len(), 3);
        let db = pair.fixtures[at].temp.path().join("messages.db");
        let mut reader = crate::store::db::open_query_readonly_at(&db).await.unwrap();
        let counts: (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM messages), (SELECT count(*) FROM v4_attempts WHERE state = 'submitted'), (SELECT count(*) FROM v4_origin_intents)"
        ).fetch_one(&mut reader).await.unwrap();
        assert_eq!(counts, (6, 6, 0));
        reader.close().await.unwrap();
    }
    pair.close().await;
}

#[tokio::test]
async fn presentation_r5_rename_reconciles_and_new_ambiguity_refuses_with_candidates() {
    let pair = Box::pin(Pair::boot()).await;
    let token = pair.token_from_roster(0).await;
    let result = pair
        .send(0, &token, SendCommand::ZynkSend, "original request")
        .await;
    let path = pair.fixtures[0].temp.path().join("messages.db");
    let mut reader = crate::store::db::open_query_readonly_at(&path)
        .await
        .unwrap();
    let mut cold = thread(&mut reader, "rrc", result["message_id"].as_str().unwrap())
        .await
        .unwrap();
    reader.close().await.unwrap();
    let messages = cold.messages.as_mut().unwrap();
    present_peer_targets(messages, HOSTS[1], NAMES[1], &HashSet::new(), |_| {
        (None, None)
    });
    let copied = messages
        .iter_mut()
        .flat_map(crate::store::history::ThreadMessage::targets_mut)
        .find(|target| target.host == HOSTS[1])
        .unwrap()
        .address
        .clone();
    assert_eq!(copied, "macmini::000010");
    set_label(&pair.fixtures[0], 0, "renamed source");
    set_label(&pair.fixtures[1], 0, "renamed target");
    let source = fixture_read_sender(pair.fixtures[0].adapter.clone(), pair.fixtures[0].roots[0])
        .await
        .unwrap();
    let id = RequestId::parse(result["request_id"].as_str().unwrap()).unwrap();
    let reconciled = pair.engines[0].reconcile(source, id).await.unwrap();
    assert_eq!(reconciled["message_id"], result["message_id"]);
    assert_eq!(reconciled["delivery_status"], "submitted");
    assert_eq!(pair.pastes(1).len(), 1);
    pair.send(0, &token, SendCommand::ZynkSend, "after rename")
        .await;

    let reverse = pair
        .send(
            1,
            "void::000010",
            SendCommand::ZynkSend,
            "seed reverse hint",
        )
        .await;
    set_label(&pair.fixtures[1], 1, "000010");
    pair.check_history(
        0,
        reverse["message_id"].as_str().unwrap(),
        &format!("pi renamed target ({token})"),
    )
    .await;
    let error = pair
        .attempt(
            0,
            &copied,
            SendCommand::ZynkReply,
            "stale token must not type",
        )
        .await
        .expect_err("a fresh literal match must make the suffix ambiguous");
    assert_eq!(error.code, "target_ambiguous", "{error:?}");
    assert_eq!(
        error.context.unwrap()["candidates"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let (_, roster) = pair.roster(0, Some(vec![BLOCK.into()])).await.unwrap();
    let hint = &roster.panes[0].pane;
    assert_eq!(hint.suffix.as_deref(), Some("0000010"));
    assert_eq!(hint.label.as_deref(), Some("renamed target"));
    assert_eq!(
        hint.remote_token(HOSTS[1], NAMES[1], |_| false),
        canonical(HOSTS[1], BLOCK)
    );
    assert_eq!(pair.pastes(1).len(), 2);
    assert_eq!(pair.pastes(0).len(), 1);

    pair.fixtures[1].model.lock().unwrap()["sessions"] = json!({"sessions":[]});
    pair.fixtures[1].publish_model();
    let refusal = pair.roster(0, None).await.unwrap_err();
    assert_eq!(refusal.code, "backend_host_unreachable");
    pair.close().await;
}
