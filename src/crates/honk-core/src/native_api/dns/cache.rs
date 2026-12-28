use std::time::{Duration, Instant, SystemTime};

use axum::{http::Uri, response::Response};
use serde_json::json;
use uuid::Uuid;

use super::{
    ApiError, ListenerSecrets, MAX_RESPONSE_BYTES, NativeState, RequestId, canonical_name,
    full_detail, invalid_query, json_response, parameters, records, timestamp, unavailable,
};
use crate::native_api::pages::{MAX_SNAPSHOTS, SNAPSHOT_TTL};
use honk_dns::cache::KeyIdentity;
use honk_dns::response::presentation::{context, parsed_question};

enum CachedAnswer {
    Positive {
        response: bytes::Bytes,
        stale_until: Instant,
    },
    Negative(u16),
}

struct ExactCacheEntry {
    id: String,
    identity: KeyIdentity,
    resolver: std::sync::Arc<str>,
    winning_view: honk_dns::outcome::WinningView,
    answer: CachedAnswer,
    expires_at: Instant,
    // Response byte limits can end a page before its row limit. Only issued
    // offsets may resume the snapshot, including on retries.
    page_start: bool,
}

struct CacheUsage {
    entries: usize,
    entry_capacity: usize,
}

struct CacheInspection {
    entries: Box<[ExactCacheEntry]>,
    usage: CacheUsage,
    bytes: usize,
}

const SNAPSHOT_BYTES: usize = 8 * 1024 * 1024;

#[derive(PartialEq, Eq)]
struct Filters {
    name: Option<String>,
    domain: Option<String>,
    types: Vec<u16>,
    expired: bool,
    full: bool,
}

impl Filters {
    fn matches(&self, identity: &KeyIdentity) -> Result<bool, records::ProjectionError> {
        let by_name = self.name.is_some() || self.domain.is_some();
        if !by_name && self.types.is_empty() {
            return Ok(true);
        }
        let query = context(identity.canonical_wire(), identity.ingress())?;
        if !self.types.is_empty() {
            let qtype = query.qtype().ok_or(records::ProjectionError::Invalid)?;
            if !self.types.contains(&qtype.get()) {
                return Ok(false);
            }
        }
        if !by_name {
            return Ok(true);
        }
        let mut name = parsed_question(&query)?.name;
        name.make_ascii_lowercase();
        Ok(self.name.as_ref().is_none_or(|filter| filter == &name)
            && self.domain.as_ref().is_none_or(|filter| name.contains(filter)))
    }
}

pub(super) struct Snapshot {
    id: String,
    instance: String,
    created: Instant,
    observed_at: String,
    filters: Filters,
    limit: usize,
    entries: Box<[ExactCacheEntry]>,
    usage: CacheUsage,
    persistent: bool,
    bytes: usize,
    wall: SystemTime,
}

pub(super) async fn serve(
    state: &NativeState,
    uri: &Uri,
    id: &RequestId,
) -> Result<Response, ApiError> {
    let (mut values, mut types) = parameters(
        uri,
        &[
            "name",
            "domain",
            "type",
            "include_expired",
            "limit",
            "cursor",
            "detail",
        ],
        id,
    )?;
    types.sort_unstable();
    let filters = Filters {
        name: values
            .get("name")
            .map(|name| canonical_name(name, id))
            .transpose()?,
        domain: values.remove("domain").map(|mut domain| {
            domain.make_ascii_lowercase();
            domain
        }),
        types,
        expired: match values.get("include_expired").map(String::as_str) {
            Some("true") => true,
            None | Some("false") => false,
            _ => return Err(invalid_query(id)),
        },
        full: full_detail(&values, id)?,
    };
    let limit = crate::native_api::pages::limit(&values, id)?;
    let api = &state.observation.dns;
    let mut snapshots = api.snapshots.lock().await;
    snapshots.retain(|snapshot| snapshot.created.elapsed() < SNAPSHOT_TTL);
    if let Some(cursor) = values.get("cursor") {
        let expired = || super::super::catalog::snapshot_expired(id);
        let (snapshot_id, offset) = cursor.split_once(':').ok_or_else(expired)?;
        if offset.starts_with(['0', '+']) {
            return Err(expired());
        }
        let position = offset.parse::<usize>().map_err(|_| expired())?;
        let snapshot = snapshots
            .iter_mut()
            .find(|snapshot| {
                snapshot.id == snapshot_id && snapshot.instance == api.recorder.instance
            })
            .ok_or_else(expired)?;
        if !snapshot
            .entries
            .get(position)
            .is_some_and(|entry| entry.page_start)
        {
            return Err(expired());
        }
        if snapshot.filters != filters || snapshot.limit != limit {
            return Err(invalid_query(id));
        }
        let secrets = state.observation.configuration.current_secrets();
        return page(snapshot, position, &secrets, id).map(|(response, _)| response);
    }
    let full = || super::super::catalog::snapshot_unavailable(id);
    if snapshots.len() >= MAX_SNAPSHOTS {
        return Err(full());
    }
    let retained = snapshots
        .iter()
        .map(|snapshot| snapshot.bytes)
        .sum::<usize>();
    let created = Instant::now();
    let wall = SystemTime::now();
    let observed_at = timestamp(wall);
    let snapshot_id = Uuid::new_v4().to_string();
    let instance = api.recorder.instance.clone();
    let overhead = size_of::<Snapshot>()
        + instance.capacity()
        + snapshot_id.capacity()
        + observed_at.capacity()
        + filters.name.as_ref().map_or(0, String::capacity)
        + filters.domain.as_ref().map_or(0, String::capacity)
        + filters.types.capacity() * size_of::<u16>();
    let available = SNAPSHOT_BYTES
        .checked_sub(retained.saturating_add(overhead))
        .ok_or_else(full)?;
    // Persistence is a property of the observed cache, frozen across pages.
    let persistent = state.dns.persistence().is_some();
    let inspection = state.dns.inspect_cache(available, created, &filters, id)?;
    let mut snapshot = Snapshot {
        id: snapshot_id,
        instance,
        created,
        observed_at,
        filters,
        limit,
        entries: inspection.entries,
        usage: inspection.usage,
        persistent,
        bytes: overhead + inspection.bytes,
        wall,
    };
    let secrets = state.observation.configuration.current_secrets();
    let (response, more) = page(&mut snapshot, 0, &secrets, id)?;
    if more {
        snapshots.push_back(snapshot);
    }
    Ok(response)
}

fn at(snapshot: &Snapshot, instant: Instant) -> String {
    let wall = if instant >= snapshot.created {
        snapshot
            .wall
            .checked_add(instant.duration_since(snapshot.created))
    } else {
        snapshot
            .wall
            .checked_sub(snapshot.created.duration_since(instant))
    };
    timestamp(wall.unwrap_or(snapshot.wall))
}

/// Returns the page and whether it ends before the snapshot does.
fn page(
    snapshot: &mut Snapshot,
    offset: usize,
    secrets: &ListenerSecrets,
    id: &RequestId,
) -> Result<(Response, bool), ApiError> {
    let mut budget = MAX_RESPONSE_BYTES - 1024;
    let entries = snapshot.entries[offset..].iter().take(snapshot.limit);
    let mut rows = Vec::with_capacity(entries.len());
    for entry in entries {
        let query = context(entry.identity.canonical_wire(), entry.identity.ingress())
            .map_err(|_| unavailable(id))?;
        let question = parsed_question(&query).map_err(|_| unavailable(id))?;
        let metadata_cost = entry.id.len() + question.name.len() + entry.resolver.len() + 512;
        let first = rows.is_empty();
        match budget.checked_sub(metadata_cost) {
            Some(rest) => budget = rest,
            None if first => budget = 0,
            None => break,
        }
        let (status, stale_until) = match &entry.answer {
            CachedAnswer::Negative(rcode) => {
                let status = match rcode {
                    0 => "NODATA".to_owned(),
                    2 => "SERVFAIL".to_owned(),
                    3 => "NXDOMAIN".to_owned(),
                    5 => "REFUSED".to_owned(),
                    other => format!("RCODE{other}"),
                };
                (status, None)
            }
            CachedAnswer::Positive {
                response,
                stale_until,
            } => {
                let mut status = records::status(response);
                if status == "NOERROR" && response.get(6..8) == Some(&[0, 0]) {
                    status = "NODATA".to_owned();
                }
                (status, Some(at(snapshot, *stale_until)))
            }
        };
        let mut row = json!({"entry_id":entry.id,"domain":question.name,"type":question.rtype,"class":question.class,"status":status,
            "resolver":entry.resolver.as_ref(),"winning_view":{"prefer":entry.winning_view.prefer,"project":entry.winning_view.project},
            "expires_at":at(snapshot,entry.expires_at),"stale_until":stale_until});
        if snapshot.filters.full {
            let answers = if let CachedAnswer::Positive { response, .. } = &entry.answer {
                let Some(answers) = records::page_row(&query, response, &mut budget, first)
                    .map_err(|_| unavailable(id))?
                else {
                    break;
                };
                answers
            } else {
                Vec::new()
            };
            row["answers"] = json!(answers);
        }
        rows.push(row);
    }
    let end = offset + rows.len();
    let more = end < snapshot.entries.len();
    let cursor = more.then(|| format!("{}:{end}", snapshot.id));
    let usage = &snapshot.usage;
    // A single entry is served whole; see `records::page_row`.
    let cap = if rows.len() > 1 {
        MAX_RESPONSE_BYTES
    } else {
        usize::MAX
    };
    let response = json_response(
        &json!({"observed_at":snapshot.observed_at,"coverage":{"positive":true,"negative":true,"persistent":snapshot.persistent},
        "entries":rows,"total":snapshot.entries.len(),"next_cursor":cursor,
        "usage":{"entries":usage.entries.to_string(),"entry_capacity":usage.entry_capacity.to_string()}}),
        cap,
        secrets,
        id,
    )?;
    if more {
        snapshot.entries[end].page_start = true;
    }
    Ok((response, more))
}

impl crate::dns::DnsService {
    fn inspect_cache(
        &self,
        max_bytes: usize,
        now: Instant,
        filters: &Filters,
        id: &RequestId,
    ) -> Result<CacheInspection, ApiError> {
        let resources = self.resources();
        let cache = &resources.cache;
        let stale_retention = Duration::from_secs(resources.pipeline.stale_retention().into());
        let mut usage = CacheUsage {
            entries: 0,
            entry_capacity: cache.capacity(),
        };
        let mut entries = Vec::new();
        let mut used = 0usize;
        cache.visit_slots(|key, slot| -> Result<(), ApiError> {
            usage.entries += 1;
            let negative = slot
                .negative
                .as_ref()
                .map(|e| &e.answer)
                .filter(|n| now < n.fresh.expires_at.into_std() || slot.positive.is_none());
            let answer = negative
                .or_else(|| slot.positive.as_ref().map(|p| &p.answer))
                .ok_or_else(|| unavailable(id))?;
            let expires_at = answer.fresh.expires_at.into_std();
            let identity = &key.identity;
            if (!filters.expired && expires_at <= now)
                || !filters.matches(identity).map_err(|_| unavailable(id))?
            {
                return Ok(());
            }
            let cached = if negative.is_some() {
                CachedAnswer::Negative(
                    honk_dns::response::response_rcode(answer.template.bytes())
                        .map_err(|_| unavailable(id))?,
                )
            } else {
                CachedAnswer::Positive {
                    response: answer.template.wire(),
                    stale_until: expires_at + stale_retention,
                }
            };
            let entry_id = cache.entry_id(slot.revision);
            // Charge shared payloads in full, plus a conservative allowance for
            // allocation headers. Negative answers retain only their inline RCODE.
            let cost = size_of::<ExactCacheEntry>()
                + 128
                + entry_id.capacity()
                + answer.resolver.len()
                + identity.canonical_wire().len()
                + match &cached {
                    CachedAnswer::Positive { response, .. } => response.len(),
                    CachedAnswer::Negative(_) => 0,
                };
            used = used
                .checked_add(cost)
                .filter(|n| *n <= max_bytes)
                .ok_or_else(|| super::super::catalog::snapshot_unavailable(id))?;
            entries.push(ExactCacheEntry {
                id: entry_id,
                identity: identity.clone(),
                resolver: answer.resolver.clone(),
                winning_view: answer.winning_view,
                answer: cached,
                expires_at,
                page_start: false,
            });
            Ok(())
        })?;
        entries.sort_unstable_by(|left, right| left.id.cmp(&right.id));
        Ok(CacheInspection {
            entries: entries.into_boxed_slice(),
            usage,
            bytes: used,
        })
    }
}
