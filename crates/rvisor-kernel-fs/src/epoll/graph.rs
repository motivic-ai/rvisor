//! Epoll nesting graph for cycle detection and `MAX_EPOLL_NESTING_DEPTH` enforcement.

use std::collections::{HashMap, HashSet};

use rvisor_kernel_abi::errno::Errno;

use super::MAX_EPOLL_NESTING_DEPTH;

#[derive(Default)]
pub(super) struct EpollGraph {
    /// `parent_ep -> (child_ep -> reference count)`.
    children: HashMap<u64, HashMap<u64, usize>>,
    /// `child_ep -> (parent_ep -> reference count)`.
    parents: HashMap<u64, HashMap<u64, usize>>,
}

impl EpollGraph {
    pub(super) fn try_add_edge(&mut self, parent: u64, child: u64) -> Result<(), Errno> {
        if parent == child {
            return Err(Errno::EINVAL);
        }
        // Check if edge already exists (multiple FDs to the same child epoll).
        if let Some(cnt) = self
            .children
            .get(&parent)
            .and_then(|m| m.get(&child))
            .copied()
            && cnt > 0
        {
            *self
                .children
                .entry(parent)
                .or_default()
                .entry(child)
                .or_insert(0) += 1;
            *self
                .parents
                .entry(child)
                .or_default()
                .entry(parent)
                .or_insert(0) += 1;
            return Ok(());
        }

        // Cycle detection: is `parent` reachable from `child` via `children`?
        if self.can_reach(child, parent) {
            return Err(Errno::ELOOP);
        }

        // Depth check: longest path ending at `parent` + 1 + longest path starting at `child`.
        let up = self.max_depth_up(parent, 0);
        let down = self.max_depth_down(child, 0);
        if up + 1 + down > MAX_EPOLL_NESTING_DEPTH {
            return Err(Errno::ELOOP);
        }

        *self
            .children
            .entry(parent)
            .or_default()
            .entry(child)
            .or_insert(0) += 1;
        *self
            .parents
            .entry(child)
            .or_default()
            .entry(parent)
            .or_insert(0) += 1;
        Ok(())
    }

    pub(super) fn remove_edge(&mut self, parent: u64, child: u64) {
        if let Some(m) = self.children.get_mut(&parent) {
            if let Some(c) = m.get_mut(&child) {
                *c = c.saturating_sub(1);
                if *c == 0 {
                    m.remove(&child);
                }
            }
            if m.is_empty() {
                self.children.remove(&parent);
            }
        }
        if let Some(m) = self.parents.get_mut(&child) {
            if let Some(c) = m.get_mut(&parent) {
                *c = c.saturating_sub(1);
                if *c == 0 {
                    m.remove(&parent);
                }
            }
            if m.is_empty() {
                self.parents.remove(&child);
            }
        }
    }

    pub(super) fn remove_node(&mut self, ep_id: u64) {
        if let Some(kids) = self.children.remove(&ep_id) {
            for child in kids.keys() {
                if let Some(pm) = self.parents.get_mut(child) {
                    pm.remove(&ep_id);
                    if pm.is_empty() {
                        self.parents.remove(child);
                    }
                }
            }
        }
        if let Some(pars) = self.parents.remove(&ep_id) {
            for parent in pars.keys() {
                if let Some(cm) = self.children.get_mut(parent) {
                    cm.remove(&ep_id);
                    if cm.is_empty() {
                        self.children.remove(parent);
                    }
                }
            }
        }
    }

    fn can_reach(&self, start: u64, goal: u64) -> bool {
        let mut visited = HashSet::new();
        let mut stack = vec![start];
        while let Some(node) = stack.pop() {
            if node == goal {
                return true;
            }
            if !visited.insert(node) {
                continue;
            }
            if let Some(kids) = self.children.get(&node) {
                for (&next, &cnt) in kids {
                    if cnt > 0 && !visited.contains(&next) {
                        stack.push(next);
                    }
                }
            }
        }
        false
    }

    fn max_depth_down(&self, node: u64, cur: usize) -> usize {
        if cur > MAX_EPOLL_NESTING_DEPTH + 1 {
            return cur;
        }
        let mut best = cur;
        if let Some(kids) = self.children.get(&node) {
            for (&next, &cnt) in kids {
                if cnt > 0 {
                    best = best.max(self.max_depth_down(next, cur + 1));
                }
            }
        }
        best
    }

    fn max_depth_up(&self, node: u64, cur: usize) -> usize {
        if cur > MAX_EPOLL_NESTING_DEPTH + 1 {
            return cur;
        }
        let mut best = cur;
        if let Some(pars) = self.parents.get(&node) {
            for (&prev, &cnt) in pars {
                if cnt > 0 {
                    best = best.max(self.max_depth_up(prev, cur + 1));
                }
            }
        }
        best
    }
}
