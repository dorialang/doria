//! Graphs whose nodes are numbered from zero.

/// The strongly connected component of each node, where `graph` holds the
/// nodes each node leads to. A component has a lower number than every other
/// component it leads to.
pub(crate) fn components<Targets>(graph: &[Targets]) -> Vec<usize>
where
    for<'a> &'a Targets: IntoIterator<Item = &'a usize>,
{
    // Iterative Kosaraju keeps recursion in the analyzed program off the host stack.
    let mut visited = vec![false; graph.len()];
    let mut finished = Vec::with_capacity(graph.len());
    for root in 0..graph.len() {
        let mut pending = vec![(root, false)];
        while let Some((node, exiting)) = pending.pop() {
            if exiting {
                finished.push(node);
            } else if !std::mem::replace(&mut visited[node], true) {
                pending.push((node, true));
                pending.extend((&graph[node]).into_iter().map(|next| (*next, false)));
            }
        }
    }
    let mut reverse = vec![Vec::new(); graph.len()];
    for (node, targets) in graph.iter().enumerate() {
        for target in targets {
            reverse[*target].push(node);
        }
    }
    let mut components = vec![None; graph.len()];
    let mut count = 0;
    for root in finished.into_iter().rev() {
        if components[root].is_some() {
            continue;
        }
        let mut pending = vec![root];
        while let Some(node) = pending.pop() {
            if components[node].is_none() {
                components[node] = Some(count);
                pending.extend(reverse[node].iter().copied());
            }
        }
        count += 1;
    }
    // Every node is finished above. A shared fallback would only merge cycles.
    components
        .into_iter()
        .map(|component| component.unwrap_or(count))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::components;

    #[test]
    fn cycles_share_a_component_that_precedes_what_it_leads_to() {
        let graph = [vec![1], vec![2, 3], vec![1], vec![], vec![4, 0]];
        let found = components(&graph);
        assert_eq!(found[1], found[2]);
        assert!(found[4] < found[0] && found[0] < found[1] && found[1] < found[3]);
    }
}
