use crate::performance::PlaybackError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Conflict {
    Keep,
    Replace,
    Append,
}
#[derive(Debug)]
pub(crate) struct Entry<T> {
    pub time: u64,
    pub priority: u8,
    pub sequence: u64,
    pub value: T,
}
/// Capacity is reserved before playback. Equal-key ordering is insertion order.
#[derive(Debug)]
pub(crate) struct Queue<T> {
    items: Vec<Entry<T>>,
    maximum: usize,
    sequence: u64,
}
impl<T> Queue<T> {
    pub fn new(maximum: usize) -> Self {
        Self {
            items: Vec::with_capacity(maximum),
            maximum,
            sequence: 0,
        }
    }
    pub fn clear(&mut self) {
        self.items.clear()
    }
    pub fn retain(&mut self, keep: impl FnMut(&Entry<T>) -> bool) {
        self.items.retain(keep)
    }
    pub fn iter(&self) -> std::slice::Iter<'_, Entry<T>> {
        self.items.iter()
    }
    pub fn peek(&self) -> Option<&Entry<T>> {
        self.items.first()
    }
    pub fn pop(&mut self) -> Option<Entry<T>> {
        if self.items.is_empty() {
            None
        } else {
            Some(self.items.remove(0))
        }
    }
    pub fn add(
        &mut self,
        time: u64,
        priority: u8,
        value: T,
        conflict: Conflict,
    ) -> Result<(), PlaybackError> {
        let sequence = self.reserve_order()?;
        self.add_ordered(time, priority, value, conflict, sequence)
    }
    pub fn reserve_order(&mut self) -> Result<u64, PlaybackError> {
        let order = self.sequence;
        self.sequence = self
            .sequence
            .checked_add(1)
            .ok_or(PlaybackError::TimeOverflow)?;
        Ok(order)
    }
    pub fn add_ordered(
        &mut self,
        time: u64,
        priority: u8,
        value: T,
        conflict: Conflict,
        sequence: u64,
    ) -> Result<(), PlaybackError> {
        let existing = if conflict == Conflict::Append {
            None
        } else {
            self.items
                .iter()
                .position(|e| e.priority == priority && e.time.abs_diff(time) < 10)
        };
        if let Some(index) = existing {
            if conflict == Conflict::Keep {
                return Ok(());
            }
            self.items.remove(index);
        } else if self.items.len() == self.maximum {
            return Err(PlaybackError::CapacityExceeded("queued events"));
        }
        let index = self
            .items
            .partition_point(|e| (e.time, e.priority, e.sequence) <= (time, priority, sequence));
        self.items.insert(
            index,
            Entry {
                time,
                priority,
                sequence,
                value,
            },
        );
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn keep_replace_append_and_priority() {
        let mut q = Queue::new(8);
        q.add(20, 1, "first", Conflict::Append).unwrap();
        q.add(29, 1, "kept", Conflict::Keep).unwrap();
        assert_eq!(q.items.len(), 1);
        q.add(30, 1, "ten apart", Conflict::Keep).unwrap();
        q.add(11, 1, "replacement", Conflict::Replace).unwrap();
        assert_eq!(q.pop().unwrap().value, "replacement");
        q.add(30, 0, "priority", Conflict::Append).unwrap();
        q.add(30, 1, "stable", Conflict::Append).unwrap();
        assert_eq!(q.pop().unwrap().value, "priority");
        assert_eq!(q.pop().unwrap().value, "ten apart");
        assert_eq!(q.pop().unwrap().value, "stable");
    }
    #[test]
    fn replacing_tick_20_with_29_reorders_past_an_unrelated_tick_25() {
        let mut q = Queue::new(2);
        q.add(20, 1, "old tempo", Conflict::Append).unwrap();
        q.add(25, 2, "other event", Conflict::Append).unwrap();
        q.add(29, 1, "replacement tempo", Conflict::Replace)
            .unwrap();
        assert_eq!(q.peek().unwrap().time, 25);
        let first = q.pop().unwrap();
        let second = q.pop().unwrap();
        assert_eq!((first.time, first.value), (25, "other event"));
        assert_eq!((second.time, second.value), (29, "replacement tempo"));
        assert!(q.pop().is_none(), "replacement must remove the old event");
    }

    #[test]
    fn bounded_queue_does_not_drop_on_overflow() {
        let mut q = Queue::new(1);
        q.add(0, 0, 1, Conflict::Append).unwrap();
        assert!(q.add(1, 0, 2, Conflict::Append).is_err());
        assert_eq!(q.pop().unwrap().value, 1);
    }
}
