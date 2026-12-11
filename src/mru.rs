//! Stable window identities ordered by observed compositor activation.
#[derive(Default)]
pub struct Mru {
    keys: Vec<usize>,
}
impl Mru {
    pub fn activated(&mut self, key: usize) {
        self.closed(key);
        self.keys.insert(0, key);
    }
    pub fn closed(&mut self, key: usize) {
        self.keys.retain(|candidate| *candidate != key);
    }
    pub fn ordered_keys(&self, protocol_order: &[usize], active: Option<usize>) -> Vec<usize> {
        let mut ordered = Vec::with_capacity(protocol_order.len());
        for key in active
            .iter()
            .chain(self.keys.iter())
            .chain(protocol_order.iter())
        {
            if protocol_order.contains(key) && !ordered.contains(key) {
                ordered.push(*key);
            }
        }
        ordered
    }
    pub fn last_focused(&self) -> Option<usize> {
        self.keys.first().copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn focus_history_precedes_unseen_windows_and_closed_keys_disappear() {
        let mut mru = Mru::default();
        for key in [10, 20, 30, 10] {
            mru.activated(key);
        }
        assert_eq!(mru.ordered_keys(&[10, 20, 30, 40], None), [10, 30, 20, 40]);
        mru.closed(30);
        assert_eq!(mru.ordered_keys(&[10, 20, 40], None), [10, 20, 40]);
        assert_eq!(mru.ordered_keys(&[10, 20, 40], Some(40)), [40, 10, 20]);
        assert!(mru.ordered_keys(&[], None).is_empty());
        assert_eq!(mru.ordered_keys(&[70], None), [70]);
    }
    #[test]
    fn repeated_activation_never_duplicates_a_window() {
        let mut mru = Mru::default();
        for key in [1, 2, 2, 2] {
            mru.activated(key);
        }
        assert_eq!(mru.ordered_keys(&[1, 2, 3], None), [2, 1, 3]);
        mru.closed(2);
        assert_eq!(mru.ordered_keys(&[1, 3], None), [1, 3]);
    }
}
