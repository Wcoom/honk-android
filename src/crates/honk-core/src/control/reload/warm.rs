use super::*;
use honk_outbound::runtime::OutboundRuntimeRegistry;
use tokio::time::Instant;

pub(in crate::control) struct WarmTask {
    generation: u64,
    stop: tokio::sync::watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl WarmTask {
    // Keep the handle in its slot until joined. If the caller is cancelled,
    // the next stop or start can still join the same task.
    async fn stop_and_join(owner: &mut Option<Self>) -> bool {
        let Some(active) = owner.as_mut() else {
            return true;
        };
        active.stop.send_replace(true);
        let joined = (&mut active.task).await;
        *owner = None;
        if let Err(error) = joined {
            warn!(%error, "Warm coordinator failed to join");
            return false;
        }
        true
    }
}

const SELECTOR_WARM_RECONCILE_INTERVAL: Duration = Duration::from_secs(10);
const SELECTOR_WARM_IDLE_CUTOFF: Duration = Duration::from_secs(60);
const SELECTOR_WARM_IDLE_POLL_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub(in crate::control) struct SelectorWarmResources {
    pub(in crate::control) generation: Arc<OutboundRuntimeRegistry>,
    pub(in crate::control) proxy_registry: Arc<ProxyRegistry>,
    pub(in crate::control) connection_pool: Arc<ConnectionPool>,
    pub(in crate::control) stats: Arc<StatsManager>,
    pub(in crate::control) selected_ids:
        Arc<parking_lot::Mutex<std::collections::HashSet<uuid::Uuid>>>,
    pub(in crate::control) bare_warm:
        Arc<parking_lot::Mutex<std::collections::HashMap<uuid::Uuid, String>>>,
}

pub(super) struct SelectorWarmCoordinator {
    pub(super) published: PublishedGenerationHandle,
    pub(super) notify: Arc<tokio::sync::Notify>,
    pub(super) resources: SelectorWarmResources,
    pub(super) stop: tokio::sync::watch::Receiver<bool>,
}

/// One configured leaf per Selector, preserving config order and deduplicating
/// nodes shared by several groups. The group manager intentionally resolves
/// the configured choice rather than liveness-falling away from it.
pub(in crate::control) fn selector_warm_candidates(
    config: &Config,
    group_manager: &GroupManager,
    generation: &OutboundRuntimeRegistry,
) -> Vec<Node> {
    if generation.is_shutdown() {
        return Vec::new();
    }
    let configured: std::collections::HashSet<uuid::Uuid> =
        config.nodes.iter().map(|node| node.id).collect();
    let mut seen = std::collections::HashSet::new();
    config
        .groups
        .iter()
        .filter(|group| group.policy == GroupPolicy::Selector)
        .filter_map(|group| {
            group_manager
                .selector_warm_node(&group.name, honk_outbound::group::SelectionNetwork::Tcp)
        })
        .filter(|node| {
            !matches!(node.protocol(), NodeProtocol::Direct | NodeProtocol::Block)
                && configured.contains(&node.id)
                && generation.get_ref(&node.id).is_some()
                && seen.insert(node.id)
        })
        .cloned()
        .collect()
}

pub(super) async fn run_selector_warm_coordinator(context: SelectorWarmCoordinator) {
    let SelectorWarmCoordinator {
        published,
        notify,
        resources,
        mut stop,
    } = context;
    let mut last_sample = None;
    let mut woken_by_notify = false;
    loop {
        let changed = notify.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        if *stop.borrow() || resources.generation.is_shutdown() {
            return;
        }
        #[cfg(test)]
        crate::test_support::autonomous_turn();
        // Only an uninterrupted run of equal, valid samples establishes idleness.
        // A manual choice forces one pass without counting as traffic.
        let idle = match resources.stats.traffic_totals() {
            Some(totals) => {
                let now = Instant::now();
                let since = match last_sample {
                    Some((previous, since)) if previous == totals && since <= now => since,
                    _ => now,
                };
                last_sample = Some((totals, since));
                !woken_by_notify && now.duration_since(since) >= SELECTOR_WARM_IDLE_CUTOFF
            }
            None => {
                last_sample = None;
                false
            }
        };
        if !idle {
            let (connect_timeout, candidates) = {
                let current = published.load();
                if !Arc::ptr_eq(&current.runtime_registry, &resources.generation) {
                    return;
                }
                let config = &current.config;
                let manager = &current.group_manager;
                (
                    Duration::from_millis(config.global.connect_timeout_ms),
                    selector_warm_candidates(config, manager, &resources.generation),
                )
            };
            reconcile_selector_warm(candidates, &resources, connect_timeout, &mut stop).await;
        }
        if *stop.borrow() || resources.generation.is_shutdown() {
            return;
        }
        let sleep_for = if idle {
            SELECTOR_WARM_IDLE_POLL_INTERVAL
        } else {
            SELECTOR_WARM_RECONCILE_INTERVAL
        };
        woken_by_notify = tokio::select! {
            biased;
            _ = stop.changed() => return,
            _ = changed => true,
            _ = tokio::time::sleep(sleep_for) => false,
        };
    }
}

async fn reconcile_selector_warm(
    candidates: Vec<Node>,
    resources: &SelectorWarmResources,
    connect_timeout: Duration,
    stop: &mut tokio::sync::watch::Receiver<bool>,
) {
    let SelectorWarmResources {
        generation,
        connection_pool,
        stats,
        selected_ids,
        bare_warm,
        ..
    } = resources;
    let desired: std::collections::HashSet<uuid::Uuid> =
        candidates.iter().map(|node| node.id).collect();
    // Leave the previous set intact until cancellable releases have completed.
    let removed: Vec<_> = selected_ids.lock().difference(&desired).copied().collect();
    for node_id in removed {
        if let Some(runtime) = generation.get_ref(&node_id) {
            tokio::select! {
                biased;
                _ = stop.changed() => return,
                _ = runtime.release_warm(honk_outbound::runtime::WarmRetention::Selector) => {}
            }
        }
        stats.clear_warm(node_id, crate::stats::WarmReason::Selector);
    }

    let stale_bare: Vec<_> = bare_warm
        .lock()
        .extract_if(|id, _| !desired.contains(id))
        .map(|(_, addr)| addr)
        .collect();
    *selected_ids.lock() = desired;
    for addr in stale_bare {
        connection_pool.purge_bare(&addr);
    }

    let mut pending = candidates.into_iter();
    let mut tasks = tokio::task::JoinSet::new();
    loop {
        if *stop.borrow() {
            tasks.shutdown().await;
            return;
        }
        while tasks.len() < 4 {
            let Some(node) = pending.next() else {
                break;
            };
            let resources = resources.clone();
            let mut cancelled = stop.clone();
            tasks.spawn(async move {
                tokio::select! {
                    biased;
                    _ = cancelled.changed() => {},
                    _ = warm_selector_candidate(node, resources, connect_timeout) => {},
                }
            });
        }
        match tasks.join_next().await {
            Some(Ok(())) => {}
            Some(Err(error)) => warn!(%error, "Selector warm dispatch failed to join"),
            None => return,
        }
    }
}

pub(in crate::control) async fn warm_selector_candidate(
    node: Node,
    resources: SelectorWarmResources,
    connect_timeout: Duration,
) {
    let Some(runtime) = resources.generation.get_ref(&node.id) else {
        return;
    };
    let work = async {
        let SelectorWarmResources {
            generation,
            proxy_registry,
            connection_pool,
            stats,
            bare_warm,
            ..
        } = &resources;
        // Purge a moved endpoint before redial: failure must not keep the old
        // socket pinned under a stable node ID.
        let descriptor = honk_outbound::descriptor::descriptor(node.protocol());
        let bare_addr =
            (descriptor.pool_bare_tcp)(&node).then(|| format!("{}:{}", node.host(), node.port));
        let stale = {
            let mut retained = bare_warm.lock();
            match (retained.get(&node.id), bare_addr.as_ref()) {
                (Some(old), Some(current)) if old == current => None,
                (Some(_), _) => retained.remove(&node.id),
                (None, _) => None,
            }
        };
        if let Some(stale) = stale {
            connection_pool.purge_bare(&stale);
            stats.clear_warm(node.id, crate::stats::WarmReason::Selector);
        }

        if descriptor.supports_warm(&node, honk_outbound::proxy::WarmRequirement::Session) {
            match proxy_registry
                .warm_session(Arc::clone(generation), node.id, connect_timeout)
                .await
            {
                Ok(honk_outbound::proxy::WarmOutcome::Ready) => {
                    let stale = bare_warm.lock().remove(&node.id);
                    if let Some(addr) = stale {
                        connection_pool.purge_bare(&addr);
                    }
                    stats.mark_warm(node.id, crate::stats::WarmReason::Selector);
                    return;
                }
                Ok(honk_outbound::proxy::WarmOutcome::NotApplicable) => {}
                Err(error) if generation.is_shutdown() => {
                    debug!(node = %node.name, %error, "Selector warm generation ended");
                    return;
                }
                Err(error) => {
                    debug!(node = %node.name, %error, "Selector warm session failed");
                    return;
                }
            }
        }

        let Some(addr) = bare_addr else {
            return;
        };
        if !connection_pool.has_live_bare_entry(&addr) {
            let epoch = honk_outbound::util::current_network_epoch();
            let stream = match generation
                .scope_dials(honk_outbound::util::connect_outbound(
                    &addr,
                    connect_timeout,
                ))
                .await
            {
                Ok(_) if generation.is_shutdown() => {
                    return;
                }
                Ok(stream) => stream,
                Err(error) => {
                    debug!(node = %node.name, %error, "Selector warm bare TCP failed");
                    return;
                }
            };
            // A full pool may accept the deposit without retaining the stream.
            if !connection_pool.deposit_tcp(epoch, &addr, stream).await
                || !connection_pool.has_live_bare_entry(&addr)
            {
                return;
            }
        }
        bare_warm.lock().insert(node.id, addr);
        stats.mark_warm(node.id, crate::stats::WarmReason::Selector);
    };
    if let Err(error) = runtime
        .scope_tasks(async {
            work.await;
            Ok(())
        })
        .await
    {
        debug!(node = %node.name, %error, "Selector warm task scope ended");
    }
}

/// Select warm candidates: the top `count` UDP leaves (latency order, capped
/// at three) of every configured group, for both IP versions. This replaces
/// winner-only warming: each pass re-evaluates the latency order, so freshly
/// measured fast leaves get reusable session state before they win a
/// selection. Cold URLTest groups contribute their full ranked list. UUIDs
/// are deduplicated across groups; direct/block leaves and nodes without a
/// reusable UDP-capable generation runtime stay out.
///
/// On top of the per-group top-N, a process-wide cap of `4 × count` keeps
/// retained resources bounded as the group count grows. The merged set is
/// re-ranked by global UDP latency and truncated, sacrificing only the
/// slowest leaves.
pub(in crate::control) fn udp_warm_candidates(
    config: &Config,
    group_manager: &GroupManager,
    generation: &OutboundRuntimeRegistry,
    count: usize,
) -> Vec<uuid::Uuid> {
    if count == 0 || generation.is_shutdown() {
        return Vec::new();
    }
    let per_group = count.min(3);
    let total_cap = count.saturating_mul(4);
    let configured_ids: std::collections::HashSet<uuid::Uuid> =
        config.nodes.iter().map(|node| node.id).collect();
    let mut selected: Vec<(uuid::Uuid, Duration)> = Vec::new();
    for group in &config.groups {
        for ipver in [IpVersion::V4, IpVersion::V6] {
            let leaves = group_manager.ranked_udp_leaves(&group.name, ipver, per_group);
            for node in leaves {
                if matches!(node.protocol(), NodeProtocol::Direct | NodeProtocol::Block)
                    || !configured_ids.contains(&node.id)
                    || generation.get_ref(&node.id).is_none()
                    || !honk_outbound::descriptor::descriptor(node.protocol())
                        .supports_warm(node, honk_outbound::proxy::WarmRequirement::Udp)
                {
                    continue;
                }
                let latency = group_manager.udp_latency(node, ipver);
                match selected.iter_mut().find(|(id, _)| *id == node.id) {
                    Some(entry) => entry.1 = entry.1.min(latency),
                    None => selected.push((node.id, latency)),
                }
            }
        }
    }
    // Stable sort: unmeasured leaves (Duration::MAX) keep their per-group
    // order below every measured one.
    selected.sort_by_key(|(_, latency)| *latency);
    selected.truncate(total_cap);
    selected.into_iter().map(|(id, _)| id).collect()
}

pub(super) async fn reconcile_udp_warm_retention(
    candidates: &[uuid::Uuid],
    generation: &OutboundRuntimeRegistry,
    stats: &StatsManager,
    retained_ids: &parking_lot::Mutex<std::collections::HashSet<uuid::Uuid>>,
) {
    let desired: std::collections::HashSet<uuid::Uuid> = candidates.iter().copied().collect();
    let removed: Vec<_> = retained_ids.lock().difference(&desired).copied().collect();
    for node_id in removed {
        if let Some(runtime) = generation.get_ref(&node_id) {
            runtime
                .release_warm(honk_outbound::runtime::WarmRetention::Udp)
                .await;
        }
        stats.clear_warm(node_id, crate::stats::WarmReason::Udp);
    }
    *retained_ids.lock() = desired;
}

/// Periodic warm coordinator: one immediate pass, then another after each
/// completed dispatch batch plus `check_interval` (floored at 10s). Every pass
/// re-ranks the per-group top-N from current probe data; handlers reuse live
/// sessions/clients, so repeat dispatch is cheap. Exits when the count is
/// disabled or the generation turns terminal (reload/shutdown replaces it).
pub(super) async fn run_udp_warm_coordinator<F, Fut>(
    published: PublishedGenerationHandle,
    generation: Arc<OutboundRuntimeRegistry>,
    stats: Arc<StatsManager>,
    dispatch: Arc<F>,
    retained_ids: Arc<parking_lot::Mutex<std::collections::HashSet<uuid::Uuid>>>,
    notify: Arc<tokio::sync::Notify>,
    mut stop: tokio::sync::watch::Receiver<bool>,
) where
    F: Fn(Arc<OutboundRuntimeRegistry>, uuid::Uuid) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = anyhow::Result<honk_outbound::proxy::WarmOutcome>> + Send + 'static,
{
    loop {
        let changed = notify.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        if *stop.borrow() || generation.is_shutdown() {
            return;
        }
        let (interval, has_work, candidates) = {
            let current = published.load();
            if !Arc::ptr_eq(&current.runtime_registry, &generation) {
                return;
            }
            let cfg = &current.config;
            let count = cfg.global.udp_warm_node_count;
            let interval = Duration::from_secs(cfg.global.check_interval_secs.max(10));
            let candidates = udp_warm_candidates(cfg, &current.group_manager, &generation, count);
            (interval, count != 0, candidates)
        };
        tokio::select! {
            biased;
            _ = stop.changed() => return,
            _ = reconcile_udp_warm_retention(&candidates, &generation, &stats, &retained_ids) => {}
        }
        if !has_work {
            return;
        }
        run_udp_warm_dispatches(
            candidates,
            generation.clone(),
            stats.clone(),
            dispatch.clone(),
            stop.clone(),
        )
        .await;
        if *stop.borrow() || generation.is_shutdown() {
            return;
        }
        tokio::select! {
            biased;
            _ = stop.changed() => return,
            _ = changed => {},
            _ = tokio::time::sleep(interval) => {},
        }
    }
}

/// Execute generation-owned warm dispatches with exactly the fixed aggregate
/// metrics contract. Neither cancellation nor a terminal generation mutates
/// outbound health or per-node error state.
pub(in crate::control) async fn run_udp_warm_dispatches<F, Fut>(
    candidates: Vec<uuid::Uuid>,
    generation: Arc<OutboundRuntimeRegistry>,
    stats: Arc<StatsManager>,
    dispatch: Arc<F>,
    stop: tokio::sync::watch::Receiver<bool>,
) where
    F: Fn(Arc<OutboundRuntimeRegistry>, uuid::Uuid) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = anyhow::Result<honk_outbound::proxy::WarmOutcome>> + Send + 'static,
{
    let mut pending = candidates.into_iter();
    let mut tasks = tokio::task::JoinSet::new();
    loop {
        if *stop.borrow() {
            tasks.shutdown().await;
            return;
        }
        while tasks.len() < 4 {
            let Some(node_id) = pending.next() else {
                break;
            };
            let generation = Arc::clone(&generation);
            let stats = Arc::clone(&stats);
            let dispatch = Arc::clone(&dispatch);
            let mut cancelled = stop.clone();
            tasks.spawn(async move {
                stats.record_udp_warm_attempt();
                let result = tokio::select! {
                    biased;
                    _ = cancelled.changed() => return,
                    result = dispatch(generation.clone(), node_id) => result,
                };
                match result {
                    Ok(honk_outbound::proxy::WarmOutcome::Ready) => {
                        stats.record_udp_warm_success();
                        stats.mark_warm(node_id, crate::stats::WarmReason::Udp);
                    }
                    Ok(honk_outbound::proxy::WarmOutcome::NotApplicable) => {}
                    Err(err) if generation.is_shutdown() => {
                        debug!("UDP warm ended with terminal generation: {err}");
                    }
                    Err(err) => {
                        debug!("UDP warm failed: {err}");
                        stats.record_udp_warm_failure();
                    }
                }
            });
        }
        let Some(result) = tasks.join_next().await else {
            return;
        };
        if let Err(err) = result
            && err.is_panic()
            && !generation.is_shutdown()
        {
            debug!("UDP warm dispatch panicked: {err}");
            stats.record_udp_warm_failure();
        }
    }
}

impl ControlPlane {
    // Serialize spawn and handle installation with stop. Never let a stale
    // starter replace a coordinator for the currently published registry.
    async fn reserve_warm_task<'a>(
        &self,
        slot: &'a tokio::sync::Mutex<Option<WarmTask>>,
        generation: &Arc<OutboundRuntimeRegistry>,
    ) -> Option<(
        tokio::sync::MutexGuard<'a, Option<WarmTask>>,
        Arc<PublishedGeneration>,
    )> {
        let mut owner = slot.lock().await;
        let snapshot = || {
            let current = self.published.load();
            (!self.shutdown_requested.requested()
                && !generation.is_shutdown()
                && Arc::ptr_eq(&current.runtime_registry, generation))
            .then_some(current)
        };
        let mut current = snapshot()?;
        if let Some(active) = owner.as_ref() {
            if active.generation == generation.generation()
                && !active.task.is_finished()
                && !*active.stop.borrow()
            {
                return None;
            }
            WarmTask::stop_and_join(&mut owner).await;
            current = snapshot()?;
        }
        Some((owner, current))
    }

    pub(in crate::control) async fn stop_udp_warm_coordinator(&self) -> bool {
        WarmTask::stop_and_join(&mut *self.udp_warm_task.lock().await).await
    }

    pub(in crate::control) async fn start_udp_warm_coordinator(
        &self,
        generation: Arc<OutboundRuntimeRegistry>,
    ) {
        let Some((mut owner, current)) = self
            .reserve_warm_task(&self.udp_warm_task, &generation)
            .await
        else {
            return;
        };
        let global = &current.config.global;
        // After disabling UDP warm, let the cancellable first pass release
        // any pins inherited from the old generation without blocking reload.
        if global.udp_warm_node_count == 0 && self.udp_warm_ids.lock().is_empty() {
            return;
        }
        let connect_timeout = Duration::from_millis(global.connect_timeout_ms);
        let proxy_registry = self.proxy_registry.clone();
        let dispatch = Arc::new(
            move |generation: Arc<OutboundRuntimeRegistry>, node_id: uuid::Uuid| {
                let proxy_registry = proxy_registry.clone();
                async move {
                    proxy_registry
                        .warm_udp(generation, node_id, connect_timeout)
                        .await
                }
            },
        );
        let (stop, stopping) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(run_udp_warm_coordinator(
            self.published(),
            generation,
            self.stats.clone(),
            dispatch,
            self.udp_warm_ids.clone(),
            self.selector_warm_notify.clone(),
            stopping,
        ));
        *owner = Some(WarmTask {
            generation: current.runtime_registry.generation(),
            stop,
            task,
        });
    }

    pub(in crate::control) async fn stop_selector_warm_coordinator(&self) -> bool {
        WarmTask::stop_and_join(&mut *self.selector_warm_task.lock().await).await
    }

    /// Pin every configured Selector leaf in this immutable runtime
    /// generation. Choice changes wake the task immediately; the periodic
    /// pass repairs independently lost sessions and consumed bare sockets.
    pub(in crate::control) async fn start_selector_warm_coordinator(
        &self,
        generation: Arc<OutboundRuntimeRegistry>,
    ) {
        let Some((mut owner, current)) = self
            .reserve_warm_task(&self.selector_warm_task, &generation)
            .await
        else {
            return;
        };
        let (stop, stopping) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(run_selector_warm_coordinator(SelectorWarmCoordinator {
            published: self.published(),
            notify: self.selector_warm_notify.clone(),
            stop: stopping,
            resources: SelectorWarmResources {
                generation,
                proxy_registry: self.proxy_registry.clone(),
                connection_pool: self.connection_pool.clone(),
                stats: self.stats.clone(),
                selected_ids: self.selector_warm_ids.clone(),
                bare_warm: self.selector_bare_warm.clone(),
            },
        }));
        *owner = Some(WarmTask {
            generation: current.runtime_registry.generation(),
            stop,
            task,
        });
    }
}
