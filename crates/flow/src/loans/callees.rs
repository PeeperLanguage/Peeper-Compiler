//! The groups of a set of bodies that call each other, for the loan check
//! (`report_waiting_loan_errors`), which checks each after those it calls.

/// The groups of nodes that reach each other through `edges`, by node,
/// each after every group it reaches (Tarjan's algorithm).
pub(super) fn callee_groups(edges: &[Vec<usize>]) -> Vec<Vec<usize>> {
    struct Walk<'e> {
        edges: &'e [Vec<usize>],
        order: Vec<Option<usize>>, // when each node was reached
        lowest: Vec<usize>,        // the earliest reached it reaches back to
        reached: usize,            // how many nodes were reached
        open: Vec<usize>,          // reached nodes not yet in a group
        in_open: Vec<bool>,
        groups: Vec<Vec<usize>>,
    }

    impl Walk<'_> {
        fn visit(&mut self, node: usize) {
            source::grow_stack(|| {
                self.order[node] = Some(self.reached);
                self.lowest[node] = self.reached;
                self.reached += 1;
                self.open.push(node);
                self.in_open[node] = true;
                for &next in &self.edges[node] {
                    match self.order[next] {
                        None => {
                            self.visit(next);
                            self.lowest[node] = self.lowest[node].min(self.lowest[next]);
                        }
                        Some(order) if self.in_open[next] => {
                            self.lowest[node] = self.lowest[node].min(order);
                        }
                        Some(_) => {}
                    }
                }
                if Some(self.lowest[node]) == self.order[node] {
                    let at = (self.open.iter().rposition(|&open| open == node))
                        .expect("a node is open until its group closes");
                    let group: Vec<usize> = self.open.drain(at..).collect();
                    for &member in &group {
                        self.in_open[member] = false;
                    }
                    self.groups.push(group);
                }
            });
        }
    }

    let mut walk = Walk {
        edges,
        order: vec![None; edges.len()],
        lowest: vec![0; edges.len()],
        reached: 0,
        open: Vec::new(),
        in_open: vec![false; edges.len()],
        groups: Vec::new(),
    };
    for node in 0..edges.len() {
        if walk.order[node].is_none() {
            walk.visit(node);
        }
    }
    walk.groups
}
