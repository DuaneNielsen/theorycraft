//! What is the signed-in person's own: the inbox their agent works from, the conversation with it on the pages, and the
//! stream that wakes it (src/inbox.rs).
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use emcp::axum::response::sse::{Event, KeepAlive, Sse};
use emcp::axum::response::{IntoResponse, Response};
use emcp::http::StatusCode;
use emcp::{AppError, AppResult, CustomHttpContext, EventFilter, Handler, JsonSchema, Method, Principal, RequestContext, SessionUse, Value, json};
use futures::StreamExt;
use serde::Deserialize;
use tokio::sync::{broadcast::error::TryRecvError, mpsc};
use tokio::time::Instant;

use super::Shared;
use super::handlers::{CREATED, OK, Reg, caller_of};
use super::refusal::lift;
use crate::inbox::{Person, Topic};
use crate::models::LedgerResult;
use crate::service::{LOCAL_USER, LedgerService};

const KEEP_ALIVE: Duration = Duration::from_secs(15);
/// How often the inbox is read again when nothing happened on this copy of the server: a step goes quiet with time alone,
/// and another copy may have taken the click.
const TICK: Duration = Duration::from_secs(15);
/// Events that come close together are one reading of the inbox.
const SETTLE: Duration = Duration::from_secs(1);
/// What waited this long without a worker taking its topic is said again.
const AGAIN: Duration = Duration::from_secs(60);
const HEARTBEAT: Duration = Duration::from_secs(30);

#[derive(Deserialize, JsonSchema)]
pub struct NoArgs {}

#[derive(Deserialize, JsonSchema)]
pub struct TakeTopicIn {
    /// benchmark:ID, question:ID or general.
    topic: String,
    /// Your own name, as the coordinator gave it to you.
    worker: String,
    /// Take the topic over from a worker that is gone.
    replace: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ReplyIn {
    topic: String,
    /// Markdown.
    text: String,
    /// The message_id or challenge_id this is about.
    answers: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct MessagesIn {
    /// Only the conversation on this topic.
    topic: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct WriteIn {
    /// The topic of the page: benchmark:ID, question:ID or general.
    topic: String,
    text: String,
}

#[derive(Deserialize)]
pub(super) struct MyEventsQuery {
    pub(super) limit: Option<usize>,
}

macro_rules! mine {
    ($ty:ident, $name:literal, $desc:expr, $status:expr, $input:ty, |$s:ident, $p:ident, $i:ident| $body:expr) => {
        pub struct $ty(Shared);
        impl Handler for $ty {
            type Input = $input;
            type Output = Value;
            const NAME: &'static str = $name;
            const DESCRIPTION: &'static str = $desc;
            const SESSION: SessionUse = SessionUse::None;
            const REST_SUCCESS_STATUS: StatusCode = $status;
            const REQUIRES_AUTH: bool = true;
            async fn call(&self, ctx: &RequestContext, $i: $input) -> AppResult<Value> {
                let ($s, multi) = (self.0.svc()?, self.0.multi_user());
                let $p = Person { id: caller_of(ctx).unwrap_or_else(|| LOCAL_USER.into()), single_user: !multi };
                lift(tokio::task::spawn_blocking(move || -> LedgerResult<Value> { $body }).await.map_err(AppError::internal)?)
            }
        }
    };
}

mine!(ReadMyInbox, "read_my_inbox", "What on Theorycraft waits for you, the agent of the signed-in person, by topic: a benchmark build or an experiment plan whose next step is yours, a message the person wrote in the app, a challenge to one of their benchmarks nobody has looked at. Each topic says which worker holds it, if one does, and new says whether anything happened on it that this worker has not seen. Call it when you connect and each time your waiting command ends. Give each topic to a worker of its own; the worker calls take_topic. Nothing listed: nothing to do, whatever woke you.", OK, NoArgs, |s, p, _i| s.read_inbox(&p));
mine!(TakeTopic, "take_topic", "For the worker of one topic: hold it, and get what to do. topic is benchmark:ID, question:ID or general. The answer has the messages the person wrote that nobody has answered (answer each with reply_in_app), read_next, the tool and arguments that read the topic's one next task, carry_on, when to stop, and not_yours, the decisions that are the person's. Call it again when you are told that something changed. A topic another worker holds is refused with topic_held; replace: true takes it over, only when that worker is gone.", OK, TakeTopicIn, |s, p, i| s.take_topic(&p, i.topic.trim(), &i.worker, i.replace == Some(true)));
mine!(ReplyInApp, "reply_in_app", "Write to the person on the page of a topic, where they are looking. answers names the message_id it answers, or the challenge_id it is about; that item then no longer waits for an agent. Use it for answers and for what you found out. A decision you need goes to ask_build_question or raise_plan_decision instead, which put buttons on the page.", OK, ReplyIn, |s, p, i| s.reply_in_app(&p, i.topic.trim(), &i.text, i.answers.as_deref()));
mine!(MyAgent, "my_agent", "Whether your agent is connected to Theorycraft: connected, or the one line to paste into it, and how many topics wait for it.", OK, NoArgs, |s, p, _i| s.agent_state(&p));
mine!(MyMessages, "my_messages", "Your conversation with your agent on one topic (benchmark:ID, question:ID or general), oldest first.", OK, MessagesIn, |s, p, i| {
    let topic = i.topic.as_deref().map(str::trim).filter(|t| !t.is_empty());
    Ok(json!({"topic": topic, "messages": s.db.app_messages(&p.id, topic)?}))
});
mine!(WriteToAgent, "write_to_agent", "Write to your agent from a page. It waits on the server until the agent has answered.", CREATED, WriteIn, |s, p, i| {
    let out = s.write_to_agent(&p, i.topic.trim(), &i.text)?;
    s.inbox_changed();
    Ok(out)
});

/// What the stream has said, and when.
#[derive(Default)]
struct Told(HashMap<(String, &'static str, String, String), Instant>);

impl Told {
    /// The topics to say now, each with the kind of what waits. `first` is the reading the stream opens with: the agent
    /// reads its inbox itself then, so what is there is said only once it has waited [`AGAIN`].
    fn due(&mut self, topics: &[Topic], first: bool, now: Instant) -> Vec<(String, &'static str)> {
        let mut out: Vec<(String, &'static str)> = Vec::new();
        let mut still = HashMap::new();
        for t in topics {
            for w in &t.waiting {
                let key = (t.topic.clone(), w.kind, w.id.clone(), w.about.clone());
                let before = self.0.get(&key).copied();
                // an item its worker has seen, or made itself, is no news
                let say = t.new && before.map_or(!first, |at| now - at >= AGAIN);
                if say && !out.iter().any(|(topic, _)| *topic == t.topic) {
                    out.push((t.topic.clone(), w.kind));
                }
                still.insert(key, if say || !t.new { now } else { before.unwrap_or(now) });
            }
        }
        self.0 = still;
        out
    }
}

async fn read(svc: &Arc<LedgerService>, p: &Person) -> Option<Vec<Topic>> {
    let (svc, p) = (svc.clone(), p.clone());
    match tokio::task::spawn_blocking(move || svc.inbox(&p)).await {
        Ok(Ok(topics)) => Some(topics),
        Ok(Err(error)) => {
            tracing::warn!(error = error.message(), "an inbox could not be read");
            None
        }
        Err(_) => None,
    }
}

async fn heard(svc: &Arc<LedgerService>, p: &Person, apart: Duration) {
    let (svc, id, at) = (svc.clone(), p.id.clone(), crate::clock::now());
    let done = tokio::task::spawn_blocking(move || svc.db.agent_heard(&id, at, chrono::Duration::seconds(apart.as_secs() as i64))).await;
    if let Ok(Err(error)) = done {
        tracing::warn!(error = error.message(), "an agent's heartbeat was not written down");
    }
}

/// Watches one inbox until nobody listens any more or the server goes away.
async fn watch(ctx: CustomHttpContext, svc: Arc<LedgerService>, p: Person, agent: bool, out: mpsc::Sender<Event>) {
    let mut ledger = std::pin::pin!(ctx.events().subscribe(EventFilter { key: None, after: None }));
    let mut own = svc.inbox_changes();
    let mut told = Told::default();
    if let Some(topics) = read(&svc, &p).await {
        told.due(&topics, true, Instant::now());
    }
    'open: loop {
        tokio::select! {
            () = out.closed() => break,
            () = tokio::time::sleep(TICK) => {}
            _ = own.recv() => {}
            ev = ledger.next() => match ev {
                Some(ev) if ev.seq > 0 => {}
                // the server's own notices: it goes away, or events were missed
                Some(ev) => if out.send(Event::default().event(ev.kind).data(ev.data.to_string())).await.is_err() { break },
                None => break,
            },
        }
        tokio::time::sleep(SETTLE).await;
        // what came meanwhile is in the reading that follows
        while !matches!(own.try_recv(), Err(TryRecvError::Empty | TryRecvError::Closed)) {}
        if agent {
            heard(&svc, &p, HEARTBEAT).await;
        }
        let Some(topics) = read(&svc, &p).await else { continue };
        for (topic, kind) in told.due(&topics, false, Instant::now()) {
            let data = json!({"for": p.id, "topic": topic, "kind": kind});
            if out.send(Event::default().event("agent.needed").data(data.to_string())).await.is_err() {
                break 'open;
            }
        }
    }
    if agent {
        heard(&svc, &p, Duration::ZERO).await;
    }
}

/// `GET /api/v1/me/events`: `agent.needed` when something starts to wait for the person's agent, and nothing of anyone
/// else's. An agent's open stream is what says that it is connected; a page a person has open is not one. The agent's waiting
/// command comes with the `listen_key` of `read_my_inbox` in place of a sign-in.
pub(super) async fn my_events(ctx: CustomHttpContext, shared: Shared, who: Option<Arc<Principal>>, key: Option<String>, limit: Option<usize>) -> Response {
    let who = who.filter(|p| p.authenticated);
    let refuse = |status: StatusCode, code: &str, message: &str| (status, emcp::axum::Json(json!({"error": {"code": code, "message": message}}))).into_response();
    let Ok(svc) = shared.svc() else { return refuse(StatusCode::SERVICE_UNAVAILABLE, "UNAVAILABLE", "the ledger is not open yet") };
    if let Some(key) = key.filter(|_| shared.multi_user()) {
        let db = svc.db.clone();
        return match tokio::task::spawn_blocking(move || db.listener(&key)).await {
            Ok(Ok(Some(id))) => stream(ctx, svc, Person { id, single_user: false }, true, limit).await,
            Ok(Ok(None)) => refuse(StatusCode::UNAUTHORIZED, "UNAUTHORIZED", "unknown listen key: take the one read_my_inbox gives"),
            _ => refuse(StatusCode::SERVICE_UNAVAILABLE, "UNAVAILABLE", "the ledger could not be read"),
        };
    }
    if shared.multi_user() && who.is_none() {
        return refuse(StatusCode::UNAUTHORIZED, "UNAUTHORIZED", "not authenticated: sign in first");
    }
    if who.as_ref().is_some_and(|p| p.api_token.is_some()) {
        return refuse(StatusCode::FORBIDDEN, super::handlers::RUNNER_TOKEN_FORBIDDEN, "a runner token has no inbox: sign in as the user instead");
    }
    let agent = !who.as_ref().is_some_and(|p| super::build::is_person(&shared, p));
    let p = Person { id: who.map_or_else(|| LOCAL_USER.into(), |p| p.subject.clone()), single_user: !shared.multi_user() };
    stream(ctx, svc, p, agent, limit).await
}

async fn stream(ctx: CustomHttpContext, svc: Arc<LedgerService>, p: Person, agent: bool, limit: Option<usize>) -> Response {
    if agent {
        // before the caller has its answer, so that whoever waits is seen to wait
        heard(&svc, &p, Duration::ZERO).await;
    }
    let (tx, rx) = mpsc::channel(8);
    tokio::spawn(watch(ctx, svc, p, agent, tx));
    let events = futures::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|ev| (Ok::<_, std::convert::Infallible>(ev), rx)) });
    Sse::new(events.take(limit.filter(|n| *n > 0).unwrap_or(usize::MAX))).keep_alive(KeepAlive::new().interval(KEEP_ALIVE)).into_response()
}

pub(super) fn register(reg: Reg, sh: &Shared) -> Reg {
    reg.mcp(ReadMyInbox(sh.clone()))
        .mcp(TakeTopic(sh.clone()))
        .mcp(ReplyInApp(sh.clone()))
        .rest(MyAgent(sh.clone()), Method::GET, "/api/v1/me/agent")
        .rest(MyMessages(sh.clone()), Method::GET, "/api/v1/me/messages")
        .rest(WriteToAgent(sh.clone()), Method::POST, "/api/v1/me/messages")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inbox::Waiting;

    fn topic(new: bool, about: &str) -> Vec<Topic> {
        let waiting = vec![Waiting { kind: "message", id: "MSG-1".into(), about: about.into() }];
        vec![Topic { topic: "benchmark:b".into(), worker: None, new, waiting, taken_at: None }]
    }

    #[test]
    fn a_thing_is_said_when_it_starts_to_wait_and_again_after_a_minute() {
        let (mut told, t0) = (Told::default(), Instant::now());
        let at = |s| t0 + Duration::from_secs(s);
        assert_eq!(told.due(&[], true, at(0)), vec![]);
        assert_eq!(told.due(&topic(true, "x"), false, at(5)), vec![("benchmark:b".to_string(), "message")]);
        assert_eq!(told.due(&topic(true, "x"), false, at(64)), vec![]);
        assert_eq!(told.due(&topic(true, "x"), false, at(65)).len(), 1);
        // a worker took it: not again, however long it takes
        assert_eq!(told.due(&topic(false, "x"), false, at(70)), vec![]);
        assert_eq!(told.due(&topic(false, "y"), false, at(500)), vec![], "its worker's own step is no news");
    }

    #[test]
    fn what_waited_already_is_said_after_a_minute_only() {
        let (mut told, t0) = (Told::default(), Instant::now());
        assert_eq!(told.due(&topic(true, "x"), true, t0), vec![]);
        assert_eq!(told.due(&topic(true, "x"), false, t0 + Duration::from_secs(59)), vec![]);
        assert_eq!(told.due(&topic(true, "x"), false, t0 + Duration::from_secs(60)).len(), 1);
    }
}
