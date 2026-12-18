//! Copy-on-write B-epsilon tree matching 9front's `sys/src/cmd/gefs/tree.c`.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;

use crate::format::{
    BLKSZ, BUFSPC, Bptr, Kvp, LEAFSPC, LeafNode, Msg, OCLEARB, OCLOBBER, ODELETE, OINSERT, OWATIME, OWGID, OWMODE,
    OWMTIME, OWMUID, OWQPATH, OWSIZE, OWSTAT, OWUID, PIVSPC, PivotEntry, PivotNode, TreeMeta, XDIRSZ,
};
use crate::io::GefsError;

/// Block access interface needed by B-epsilon tree operations.
pub trait TreeStore {
    fn read_checked(&mut self, bp: Bptr) -> Result<[u8; BLKSZ], GefsError>;
    fn alloc_write(&mut self, bgen: i64, blk: &[u8; BLKSZ]) -> Result<Bptr, GefsError>;
    /// Notes that `bp` was replaced in a tree of generation `tree_gen`. Takes
    /// effect only if the surrounding transaction ends successfully.
    fn retire_block(&mut self, tree_gen: i64, bp: Bptr) -> Result<(), GefsError>;
    /// Starts a tree update. `exclusive` is true when no snapshot was cloned
    /// from the tree, so its own-generation blocks are shared with nobody.
    fn begin_txn(&mut self, exclusive: bool);
    /// Ends a tree update: on success the replaced blocks are reclaimed, on
    /// failure the blocks the update allocated are returned.
    fn end_txn(&mut self, ok: bool);
}

/// Applies one B-epsilon message (`OINSERT`, `ODELETE`, `OWSTAT`, …) to an
/// optional existing value.
#[must_use]
pub fn apply_msg(existing: Option<Vec<u8>>, msg: &Msg) -> Option<Vec<u8>> {
    match msg.op {
        OINSERT => Some(msg.v.clone()),
        ODELETE | OCLEARB | OCLOBBER => None,
        OWSTAT => {
            let mut val = existing?;
            if val.len() != XDIRSZ || msg.v.is_empty() {
                return Some(val);
            }
            let flags = msg.v[0];
            let mut p = 1usize;
            if flags & OWSIZE != 0 && p + 8 <= msg.v.len() {
                val[41..49].copy_from_slice(&msg.v[p..p + 8]);
                p += 8;
            }
            if flags & OWMODE != 0 && p + 4 <= msg.v.len() {
                val[21..25].copy_from_slice(&msg.v[p..p + 4]);
                p += 4;
            }
            if flags & OWMTIME != 0 && p + 8 <= msg.v.len() {
                val[33..41].copy_from_slice(&msg.v[p..p + 8]);
                p += 8;
            }
            if flags & OWATIME != 0 && p + 8 <= msg.v.len() {
                val[25..33].copy_from_slice(&msg.v[p..p + 8]);
                p += 8;
            }
            if flags & OWUID != 0 && p + 4 <= msg.v.len() {
                val[49..53].copy_from_slice(&msg.v[p..p + 4]);
                p += 4;
            }
            if flags & OWGID != 0 && p + 4 <= msg.v.len() {
                val[53..57].copy_from_slice(&msg.v[p..p + 4]);
                p += 4;
            }
            if flags & OWMUID != 0 && p + 4 <= msg.v.len() {
                val[57..61].copy_from_slice(&msg.v[p..p + 4]);
                p += 4;
            }
            if flags & OWQPATH != 0 && p + 8 <= msg.v.len() {
                val[8..16].copy_from_slice(&msg.v[p..p + 8]);
            }
            Some(val)
        }
        _ => existing,
    }
}

/// Finds the child pivot index covering `key` (largest `i` with `pivots[i].k <= key`).
fn find_pivot_idx(pivots: &[PivotEntry], key: &[u8]) -> usize {
    let idx = pivots.partition_point(|p| p.k.as_slice() <= key);
    idx.saturating_sub(1)
}

/// Point lookup in a B-epsilon tree, merging buffered pivot messages along the
/// root-to-leaf path.
pub fn lookup<S: TreeStore>(store: &mut S, tree: &TreeMeta, key: &[u8]) -> Result<Option<Vec<u8>>, GefsError> {
    let mut bp = tree.bp;
    let mut ht = tree.ht;
    // Buffered messages per level (root first = newest, leaf last = oldest).
    let mut level_msgs: Vec<Vec<Msg>> = Vec::new();

    while ht > 1 {
        let raw = store.read_checked(bp)?;
        let piv = PivotNode::unpack(&raw)?;
        if piv.pivots.is_empty() {
            return Err(GefsError::Corrupt(String::from("empty pivot")));
        }
        let matching: Vec<Msg> = piv.msgs.into_iter().filter(|m| m.k.as_slice() == key).collect();
        if !matching.is_empty() {
            level_msgs.push(matching);
        }
        let ci = find_pivot_idx(&piv.pivots, key);
        bp = piv.pivots[ci].bp;
        ht -= 1;
    }

    let raw = store.read_checked(bp)?;
    let leaf = LeafNode::unpack(&raw)?;
    let mut val = leaf
        .kvs
        .binary_search_by(|kv| kv.k.as_slice().cmp(key))
        .ok()
        .map(|i| leaf.kvs[i].v.clone());

    // Apply buffered messages from lowest pivot (oldest) up to root (newest).
    for msgs in level_msgs.into_iter().rev() {
        for m in &msgs {
            val = apply_msg(val, m);
        }
    }
    Ok(val)
}

/// Key-value pair list returned by [`scan_prefix`].
pub type ScanRows = Vec<(Vec<u8>, Vec<u8>)>;

/// Range scan returning all `(key, val)` pairs whose key starts with `prefix`
/// in strictly ascending lexicographical order.
pub fn scan_prefix<S: TreeStore>(store: &mut S, tree: &TreeMeta, prefix: &[u8]) -> Result<ScanRows, GefsError> {
    let mut acc: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    scan_node(store, tree.bp, tree.ht, prefix, &mut acc)?;
    Ok(acc.into_iter().collect())
}

fn scan_node<S: TreeStore>(
    store: &mut S,
    bp: Bptr,
    ht: u32,
    prefix: &[u8],
    acc: &mut BTreeMap<Vec<u8>, Vec<u8>>,
) -> Result<(), GefsError> {
    let raw = store.read_checked(bp)?;
    if ht == 1 {
        let leaf = LeafNode::unpack(&raw)?;
        for kv in leaf.kvs {
            if kv.k.starts_with(prefix) {
                acc.insert(kv.k, kv.v);
            }
        }
        return Ok(());
    }

    let piv = PivotNode::unpack(&raw)?;
    // Compute exclusive upper bound for keys starting with `prefix`.
    let upper = next_prefix(prefix);
    let n = piv.pivots.len();
    for i in 0..n {
        let lo = piv.pivots[i].k.as_slice();
        let hi = if i + 1 < n {
            Some(piv.pivots[i + 1].k.as_slice())
        } else {
            None
        };
        if let Some(h) = hi
            && h <= prefix
        {
            continue;
        }
        if let Some(ref u) = upper
            && lo >= u.as_slice()
        {
            break;
        }
        scan_node(store, piv.pivots[i].bp, ht - 1, prefix, acc)?;
    }

    // Apply this pivot's buffered messages on top of child results.
    for m in &piv.msgs {
        if m.k.starts_with(prefix) {
            let cur = acc.remove(&m.k);
            if let Some(nv) = apply_msg(cur, m) {
                acc.insert(m.k.clone(), nv);
            }
        }
    }
    Ok(())
}

fn next_prefix(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut out = prefix.to_vec();
    while let Some(last) = out.last_mut() {
        if *last < 0xff {
            *last += 1;
            return Some(out);
        }
        out.pop();
    }
    None
}

enum UpsertOut {
    Single(Bptr, u16),
    Split(Vec<PivotEntry>),
}

/// Applies a batch of messages (`OINSERT`, `ODELETE`, `OWSTAT`, …) to `tree`
/// copy-on-write, updating `tree.bp` and `tree.ht` in place.
pub fn upsert<S: TreeStore>(store: &mut S, tree: &mut TreeMeta, msgs: Vec<Msg>) -> Result<(), GefsError> {
    if msgs.is_empty() {
        return Ok(());
    }
    store.begin_txn(tree.nref == 0);
    let res = upsert_txn(store, tree, msgs);
    store.end_txn(res.is_ok());
    res
}

fn upsert_txn<S: TreeStore>(store: &mut S, tree: &mut TreeMeta, mut msgs: Vec<Msg>) -> Result<(), GefsError> {
    msgs.sort_by(|a, b| a.k.cmp(&b.k));
    let bgen = tree.tgen;
    let res = upsert_node(store, tree.bp, tree.ht, bgen, msgs)?;
    match res {
        UpsertOut::Single(bp, _) => {
            tree.bp = bp;
        }
        UpsertOut::Split(mut entries) => {
            // Leftmost pivot key in root is empty so any smaller future key routes to child 0.
            if let Some(first) = entries.first_mut() {
                first.k.clear();
            }
            let mut cur_entries = entries;
            let mut cur_ht = tree.ht;
            loop {
                let root = PivotNode {
                    pivots: cur_entries,
                    msgs: Vec::new(),
                };
                if root.piv_bytes() <= PIVSPC {
                    let raw = root.pack()?;
                    let bp = store.alloc_write(bgen, &raw)?;
                    tree.bp = bp;
                    tree.ht = cur_ht + 1;
                    break;
                }
                let split = split_pivot(store, bgen, root.pivots, Vec::new())?;
                cur_entries = split;
                if let Some(first) = cur_entries.first_mut() {
                    first.k.clear();
                }
                cur_ht += 1;
            }
        }
    }
    Ok(())
}

fn merge_leaf_kvs(existing: Vec<Kvp>, msgs: &[Msg]) -> Vec<Kvp> {
    let mut map: BTreeMap<Vec<u8>, Vec<u8>> = existing.into_iter().map(|kv| (kv.k, kv.v)).collect();
    for m in msgs {
        let cur = map.remove(&m.k);
        if let Some(nv) = apply_msg(cur, m) {
            map.insert(m.k.clone(), nv);
        }
    }
    map.into_iter().map(|(k, v)| Kvp { k, v }).collect()
}

fn write_leaf<S: TreeStore>(store: &mut S, bgen: i64, kvs: Vec<Kvp>) -> Result<(Bptr, u16), GefsError> {
    let node = LeafNode { kvs };
    #[allow(clippy::cast_possible_truncation)]
    let fill = node.fill() as u16;
    let raw = node.pack()?;
    let bp = store.alloc_write(bgen, &raw)?;
    Ok((bp, fill))
}

fn split_leaf<S: TreeStore>(store: &mut S, bgen: i64, kvs: Vec<Kvp>) -> Result<Vec<PivotEntry>, GefsError> {
    // Partition into balanced chunks each <= LEAFSPC / 2 (or at least 1 entry if large).
    let target = (LEAFSPC * 3) / 5;
    let mut chunks: Vec<Vec<Kvp>> = Vec::new();
    let mut cur: Vec<Kvp> = Vec::new();
    let mut cur_bytes = 0usize;

    for kv in kvs {
        let sz = 2 + 2 + kv.k.len() + 2 + kv.v.len();
        if !cur.is_empty() && cur_bytes + sz > target {
            chunks.push(core::mem::take(&mut cur));
            cur_bytes = 0;
        }
        cur_bytes += sz;
        cur.push(kv);
    }
    if !cur.is_empty() {
        chunks.push(cur);
    }

    // Rebalance last chunk if it's tiny and previous chunk has >= 2 items.
    if chunks.len() >= 2 && chunks.last().is_some_and(|c| c.len() == 1) {
        let len = chunks.len();
        if chunks[len - 2].len() > 2 {
            let moved = chunks[len - 2].pop().expect("len > 2");
            chunks[len - 1].insert(0, moved);
        }
    }

    let mut out = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        let first_key = chunk[0].k.clone();
        let (bp, fill) = write_leaf(store, bgen, chunk)?;
        out.push(PivotEntry { k: first_key, bp, fill });
    }
    Ok(out)
}

fn split_pivot<S: TreeStore>(
    store: &mut S,
    bgen: i64,
    pivots: Vec<PivotEntry>,
    msgs: Vec<Msg>,
) -> Result<Vec<PivotEntry>, GefsError> {
    let target = (PIVSPC * 3) / 5;
    let mut chunks: Vec<Vec<PivotEntry>> = Vec::new();
    let mut cur: Vec<PivotEntry> = Vec::new();
    let mut cur_bytes = 0usize;

    for p in pivots {
        let sz = 2 + 2 + p.k.len() + 2 + 26;
        if !cur.is_empty() && cur_bytes + sz > target {
            chunks.push(core::mem::take(&mut cur));
            cur_bytes = 0;
        }
        cur_bytes += sz;
        cur.push(p);
    }
    if !cur.is_empty() {
        chunks.push(cur);
    }

    // Partition any remaining messages across the new pivot chunks.
    let mut chunk_msgs: Vec<Vec<Msg>> = (0..chunks.len()).map(|_| Vec::new()).collect();
    for m in msgs {
        let mut ci = 0;
        for (i, ch) in chunks.iter().enumerate() {
            if ch[0].k.as_slice() <= m.k.as_slice() {
                ci = i;
            }
        }
        chunk_msgs[ci].push(m);
    }

    let mut out = Vec::with_capacity(chunks.len());
    for (ch, ms) in chunks.into_iter().zip(chunk_msgs) {
        let first_key = ch[0].k.clone();
        let node = PivotNode { pivots: ch, msgs: ms };
        #[allow(clippy::cast_possible_truncation)]
        let fill = node.fill() as u16;
        let raw = node.pack()?;
        let bp = store.alloc_write(bgen, &raw)?;
        out.push(PivotEntry { k: first_key, bp, fill });
    }
    Ok(out)
}

fn upsert_node<S: TreeStore>(
    store: &mut S,
    bp: Bptr,
    ht: u32,
    bgen: i64,
    msgs: Vec<Msg>,
) -> Result<UpsertOut, GefsError> {
    let raw = store.read_checked(bp)?;
    store.retire_block(bgen, bp)?;

    if ht == 1 {
        let leaf = LeafNode::unpack(&raw)?;
        let merged = merge_leaf_kvs(leaf.kvs, &msgs);
        let probe = LeafNode { kvs: merged };
        if probe.fill() <= LEAFSPC {
            let (new_bp, fill) = write_leaf(store, bgen, probe.kvs)?;
            return Ok(UpsertOut::Single(new_bp, fill));
        }
        let entries = split_leaf(store, bgen, probe.kvs)?;
        return Ok(UpsertOut::Split(entries));
    }

    let mut piv = PivotNode::unpack(&raw)?;
    // Merge new messages after existing messages (stable sort keeps older before newer).
    let mut all_msgs = piv.msgs;
    all_msgs.extend(msgs);
    all_msgs.sort_by(|a, b| a.k.cmp(&b.k));

    let buf_bytes: usize = all_msgs.iter().map(|m| 2 + 1 + 2 + m.k.len() + 2 + m.v.len()).sum();
    if buf_bytes <= BUFSPC {
        piv.msgs = all_msgs;
        #[allow(clippy::cast_possible_truncation)]
        let fill = piv.fill() as u16;
        let packed = piv.pack()?;
        let new_bp = store.alloc_write(bgen, &packed)?;
        return Ok(UpsertOut::Single(new_bp, fill));
    }

    // Buffer exceeded BUFSPC: flush messages down into children.
    let n = piv.pivots.len();
    let mut buckets: Vec<Vec<Msg>> = (0..n).map(|_| Vec::new()).collect();
    for m in all_msgs {
        let ci = find_pivot_idx(&piv.pivots, &m.k);
        buckets[ci].push(m);
    }

    let mut new_pivots = Vec::with_capacity(n + 4);
    for (i, (pe, child_msgs)) in piv.pivots.into_iter().zip(buckets).enumerate() {
        if child_msgs.is_empty() {
            new_pivots.push(pe);
            continue;
        }
        let orig_lo = pe.k;
        match upsert_node(store, pe.bp, ht - 1, bgen, child_msgs)? {
            UpsertOut::Single(new_bp, fill) => {
                new_pivots.push(PivotEntry {
                    k: orig_lo,
                    bp: new_bp,
                    fill,
                });
            }
            UpsertOut::Split(mut split_entries) => {
                // Preserve leftmost separator key of child 0 so parent bounds stay invariant.
                if i == 0
                    && let Some(first) = split_entries.first_mut()
                {
                    first.k = orig_lo;
                }
                new_pivots.extend(split_entries);
            }
        }
    }

    let probe = PivotNode {
        pivots: new_pivots,
        msgs: Vec::new(),
    };
    if probe.piv_bytes() <= PIVSPC {
        #[allow(clippy::cast_possible_truncation)]
        let fill = probe.fill() as u16;
        let packed = probe.pack()?;
        let new_bp = store.alloc_write(bgen, &packed)?;
        return Ok(UpsertOut::Single(new_bp, fill));
    }
    let split = split_pivot(store, bgen, probe.pivots, Vec::new())?;
    Ok(UpsertOut::Split(split))
}
