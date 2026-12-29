//! `GET /api/v1/events`: the ledger's event stream over SSE, whole or narrowed to what a caller asks for.
//!
//! An open stream that brings an agent the owner's answer on a build is also the sign that the agent listens for it
//! (src/waiters.rs).
use std::sync::Arc;
use std::time::Duration;

use emcp::axum::http::HeaderMap;
use emcp::axum::response::sse::{Event, KeepAlive, Sse};
use emcp::axum::response::{IntoResponse, Response};
use emcp::{CustomHttpContext, EventFilter, StoredEvent};
use futures::StreamExt;
use serde::Deserialize;
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

use crate::service::LedgerService;

const KEEP_ALIVE: Duration = Duration::from_secs(15);
/// How often an open stream is written down as heard. Well inside the two minutes after which its agent counts as gone.
const HEARTBEAT: Duration = Duration::from_secs(30);

/// What to hear. Each field but `limit` is a comma-separated list. An event about any of the benchmarks, questions and
/// experiments named passes, and with none named every event does; `event` then keeps only the types it names.
#[derive(Default, Deserialize)]
pub(super) struct EventsQuery {
    benchmark_id: Option<String>,
    question_id: Option<String>,
    /// A wave or a step of an experiment plan.
    experiment: Option<String>,
    /// Event types: `run.completed`, or `plan.*` for all that start with `plan.`.
    event: Option<String>,
    /// End the stream after this many events, so that a plain HTTP call can wait for the next one.
    limit: Option<usize>,
}

fn names(list: &Option<String>) -> impl Iterator<Item = &str> {
    list.iter().flat_map(|l| l.split(',')).map(str::trim).filter(|n| !n.is_empty())
}

impl EventsQuery {
    fn wants(&self, ev: &StoredEvent) -> bool {
        // the stream's own notices (a gap in the history, the server going away) are for every listener
        if ev.seq == 0 {
            return true;
        }
        let is = |field: &str, name: &str| ev.data[field].as_str() == Some(name);
        let about_question = |q: &str| {
            ev.key == q || is("question_id", q) || (is("id", q) && ev.data["entity"].as_str().is_some_and(|e| e.starts_with("question")))
        };
        let mut scopes = names(&self.benchmark_id)
            .map(|b| ev.key == b || is("benchmark_id", b))
            .chain(names(&self.question_id).map(about_question))
            .chain(names(&self.experiment).map(|x| is("node_id", x) || is("wave", x)))
            .peekable();
        (scopes.peek().is_none() || scopes.any(|yes| yes)) && self.wants_type(&ev.kind)
    }

    fn wants_type(&self, kind: &str) -> bool {
        let mut types = names(&self.event).map(|t| t.strip_suffix('*').map_or(kind == t, |start| kind.starts_with(start))).peekable();
        types.peek().is_none() || types.any(|yes| yes)
    }

    /// The benchmarks on whose builds this stream hears the owner's answer: those it names, never all of them.
    fn waits_on(&self) -> Vec<String> {
        if self.wants_type("build.owner_acted") { names(&self.benchmark_id).map(str::to_owned).collect() } else { Vec::new() }
    }
}

/// The sign of life of an open stream: written down when it opens, every [`HEARTBEAT`] while it lasts, and when it ends.
struct Heartbeat {
    svc: Arc<LedgerService>,
    builds: Arc<[String]>,
    runtime: Handle,
    beat: Option<JoinHandle<()>>,
}

impl Heartbeat {
    async fn start(svc: Arc<LedgerService>, builds: Vec<String>) -> Self {
        let mut this = Self { svc, builds: builds.into(), runtime: Handle::current(), beat: None };
        // heard before the caller has its answer, so that whoever waits is seen to wait
        let _ = this.heard(Duration::ZERO).await;
        let (svc, builds, runtime) = (this.svc.clone(), this.builds.clone(), this.runtime.clone());
        this.beat = Some(tokio::spawn(async move {
            loop {
                tokio::time::sleep(HEARTBEAT).await;
                // of several streams on one build, one writes
                let _ = heard(&runtime, &svc, &builds, HEARTBEAT / 2).await;
            }
        }));
        this
    }

    fn heard(&self, apart: Duration) -> JoinHandle<()> {
        heard(&self.runtime, &self.svc, &self.builds, apart)
    }
}

impl Drop for Heartbeat {
    fn drop(&mut self) {
        if let Some(beat) = &self.beat {
            beat.abort();
        }
        drop(self.heard(Duration::ZERO));
    }
}

fn heard(runtime: &Handle, svc: &Arc<LedgerService>, builds: &Arc<[String]>, apart: Duration) -> JoinHandle<()> {
    let (svc, builds, at) = (svc.clone(), builds.clone(), crate::clock::now());
    runtime.spawn_blocking(move || {
        for id in builds.iter() {
            if let Err(error) = svc.db.waiter_heard(id, at, chrono::Duration::seconds(apart.as_secs() as i64)) {
                tracing::warn!(benchmark_id = %id, %error, "a waiter's heartbeat was not written down");
            }
        }
    })
}

/// Each event is `id: <seq>`, `event: <type>`, `data: <json>`; `Last-Event-ID` resumes after that event.
pub(super) async fn events_sse(ctx: CustomHttpContext, svc: Option<Arc<LedgerService>>, headers: HeaderMap, q: EventsQuery) -> Response {
    let after = headers.get("last-event-id").and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse().ok());
    let waits_on = q.waits_on();
    let heartbeat = match svc.filter(|_| !waits_on.is_empty()) {
        Some(svc) => Some(Heartbeat::start(svc, waits_on).await),
        None => None,
    };
    let limit = q.limit.filter(|n| *n > 0).unwrap_or(usize::MAX);
    let wanted = ctx.events().subscribe(EventFilter { key: None, after }).filter(move |ev| std::future::ready(q.wants(ev))).take(limit);
    let stream = wanted.map(move |ev| {
        // kept for as long as the stream lasts
        let _ = &heartbeat;
        let out = Event::default().event(ev.kind).data(ev.data.to_string());
        Ok::<_, std::convert::Infallible>(if ev.seq > 0 { out.id(ev.seq.to_string()) } else { out })
    });
    Sse::new(stream).keep_alive(KeepAlive::new().interval(KEEP_ALIVE)).into_response()
}
