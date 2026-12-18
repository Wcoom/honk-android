use super::*;

impl ConnectionTracker {
    pub(crate) fn enable_native(&self) {
        let mut count = self.consumer_transition.lock();
        *count += 1;
        if *count == 1 {
            self.set_consumer(NATIVE_CONSUMER, true);
        }
    }

    pub(crate) fn disable_native(&self) {
        let mut count = self.consumer_transition.lock();
        if *count == 0 {
            return;
        }
        *count -= 1;
        if *count != 0 {
            return;
        }
        self.set_consumer(NATIVE_CONSUMER, false);
    }

    /// The visitor must not re-enter the tracker or acquire control-plane locks.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn visit(&self, mut visitor: impl FnMut(&ConnectionEntry)) {
        for entry in &self.entries {
            visitor(&entry.value().entry);
        }
    }

    /// Visits each live connection together with its admission-time native attribution.
    /// The visitor must not re-enter the tracker or acquire control-plane locks.
    #[cfg_attr(not(feature = "native-api"), allow(dead_code))]
    pub(crate) fn visit_native(
        &self,
        mut visitor: impl FnMut(&ConnectionEntry, Option<&NativeAttribution>),
    ) {
        for entry in &self.entries {
            let tracked = entry.value();
            visitor(
                &tracked.entry,
                tracked
                    .owner
                    .as_ref()
                    .and_then(|owner| owner.attribution.as_deref()),
            );
        }
    }

    pub(crate) fn rule_traffic_snapshot(
        &self,
        generation: u64,
        slot_count: usize,
        deadline: Instant,
    ) -> Option<Vec<(u64, u64)>> {
        // A connection is either live or flushed, never both. Live counters are sampled independently.
        let table = self.rule_accounting.try_write_until(deadline)?;
        if Instant::now() >= deadline {
            return None;
        }
        let mut totals = vec![(0u64, 0u64); slot_count];
        match table.generation {
            None => {}
            Some(current) if current != generation => return None,
            Some(_) => {
                let length = slot_count.min(table.closed.len());
                let slots = &mut totals[..length];
                for (index, (slot, (up, down))) in slots.iter_mut().zip(&table.closed).enumerate() {
                    if index.is_multiple_of(256) && Instant::now() >= deadline {
                        return None;
                    }
                    *slot = (up.load(Ordering::Relaxed), down.load(Ordering::Relaxed));
                }
                for (index, tracked) in self.entries.iter().enumerate() {
                    if index.is_multiple_of(256) && Instant::now() >= deadline {
                        return None;
                    }
                    let entry = &tracked.entry;
                    if let Some((up, down)) =
                        entry.rule_slot(generation).and_then(|i| slots.get_mut(i))
                    {
                        *up = up.saturating_add(entry.upload.load(Ordering::Relaxed));
                        *down = down.saturating_add(entry.download.load(Ordering::Relaxed));
                    }
                }
            }
        }
        (Instant::now() < deadline).then_some(totals)
    }
}
