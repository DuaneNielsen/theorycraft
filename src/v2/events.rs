//! `GET /api/v1/events`: the ledger's event stream over SSE, whole or narrowed to what a caller asks for.
use std::time::Duration;

use emcp::axum::extract::{Query, State};
use emcp::axum::http::HeaderMap;
use emcp::axum::response::sse::{Event, KeepAlive, Sse};
use emcp::axum::response::{IntoResponse, Response};
use emcp::{CustomHttpContext, EventFilter, StoredEvent};
use futures::StreamExt;
use serde::Deserialize;

const KEEP_ALIVE: Duration = Duration::from_secs(15);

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
        let of_type = |t: &str| t.strip_suffix('*').map_or(ev.kind == t, |start| ev.kind.starts_with(start));
        let about_question = |q: &str| {
            ev.key == q || is("question_id", q) || (is("id", q) && ev.data["entity"].as_str().is_some_and(|e| e.starts_with("question")))
        };
        let mut scopes = names(&self.benchmark_id)
            .map(|b| ev.key == b || is("benchmark_id", b))
            .chain(names(&self.question_id).map(about_question))
            .chain(names(&self.experiment).map(|x| is("node_id", x) || is("wave", x)))
            .peekable();
        let mut types = names(&self.event).map(of_type).peekable();
        (scopes.peek().is_none() || scopes.any(|yes| yes)) && (types.peek().is_none() || types.any(|yes| yes))
    }
}

/// Each event is `id: <seq>`, `event: <type>`, `data: <json>`; `Last-Event-ID` resumes after that event.
pub(super) async fn events_sse(State(ctx): State<CustomHttpContext>, headers: HeaderMap, Query(q): Query<EventsQuery>) -> Response {
    let after = headers.get("last-event-id").and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse().ok());
    let limit = q.limit.filter(|n| *n > 0).unwrap_or(usize::MAX);
    let wanted = ctx.events().subscribe(EventFilter { key: None, after }).filter(move |ev| std::future::ready(q.wants(ev))).take(limit);
    let stream = wanted.map(|ev| {
        let out = Event::default().event(ev.kind).data(ev.data.to_string());
        Ok::<_, std::convert::Infallible>(if ev.seq > 0 { out.id(ev.seq.to_string()) } else { out })
    });
    Sse::new(stream).keep_alive(KeepAlive::new().interval(KEEP_ALIVE)).into_response()
}
