//! Redaction and the structure tree: tags must not keep what was removed from the page.
//!
//! Marked content (MCIDs) that applying redactions changed is found by comparing each MCID's
//! operators before and after. Elements owning such content lose their alternate text, actual
//! text and expansion (which may spell out the removed words);
//! references to marked content that is now empty are dropped from the element.

use std::collections::{HashMap, HashSet};

use pdfcraft_cos::{Dict, Document, ObjRef, Object};

/// Each MCID's operators (serialized), and whether anything is still drawn inside it.
fn by_mcid(doc: &Document, resources: &Dict, data: &[u8]) -> HashMap<i64, (Vec<u8>, bool)> {
    let mut out: HashMap<i64, (Vec<u8>, bool)> = HashMap::new();
    let mut stack: Vec<Option<i64>> = Vec::new();
    for op in pdfcraft_content::parse(data).ops {
        match op.op.as_slice() {
            b"BDC" => {
                let id = match op.operands.get(1) {
                    Some(Object::Name(n)) => resources.get(b"Properties").and_then(|p| {
                        let props = doc.resolve(p);
                        let prop = doc.resolve(props.as_dict()?.get(n)?);
                        prop.as_dict()?.int(b"MCID")
                    }),
                    Some(p) => doc.resolve(p).as_dict().and_then(|d| d.int(b"MCID")),
                    _ => None,
                };
                if let Some(id) = id {
                    out.entry(id).or_default();
                }
                stack.push(id);
                continue;
            }
            b"BMC" => {
                stack.push(None);
                continue;
            }
            b"EMC" => {
                stack.pop();
                continue;
            }
            _ => {}
        }
        let draws = match op.op.as_slice() {
            b"Tj" | b"'" | b"\"" => op.operands.last().and_then(Object::as_string).is_some_and(|s| !s.bytes.is_empty()),
            b"TJ" => {
                op.operands.first().and_then(Object::as_array).is_some_and(|a| a.iter().any(|x| x.as_string().is_some_and(|s| !s.bytes.is_empty())))
            }
            b"f" | b"F" | b"f*" | b"B" | b"B*" | b"b" | b"b*" | b"S" | b"s" | b"sh" | b"Do" | b"BI" => true,
            _ => false,
        };
        let mut bytes = Vec::new();
        pdfcraft_content::write_op(&op, &mut bytes);
        for id in stack.iter().flatten() {
            let e = out.entry(*id).or_default();
            e.0.extend_from_slice(&bytes);
            e.1 |= draws;
        }
    }
    out
}

/// The MCIDs whose content changed between `before` and `after`, and those left empty.
pub(crate) fn touched(doc: &Document, resources: &Dict, before: &[u8], after: &[u8]) -> (HashSet<i64>, HashSet<i64>) {
    let (b, a) = (by_mcid(doc, resources, before), by_mcid(doc, resources, after));
    let mut changed = HashSet::new();
    let mut empty = HashSet::new();
    for (id, (ops, _)) in &b {
        match a.get(id) {
            Some((new, draws)) => {
                if new != ops {
                    changed.insert(*id);
                }
                if !draws {
                    empty.insert(*id);
                }
            }
            None => {
                changed.insert(*id);
                empty.insert(*id);
            }
        }
    }
    (changed, empty)
}

fn mcid_of(doc: &Document, o: &Object, page: Option<ObjRef>, target: ObjRef, stream: Option<(ObjRef, ObjRef)>) -> Option<i64> {
    match &*doc.resolve(o) {
        Object::Int(n) if page == Some(target) && stream.is_none() => Some(*n),
        Object::Dict(m) if m.name(b"Type") == Some(b"MCR") => {
            let pg = m.get(b"Pg").and_then(Object::as_ref).or(page);
            let stm = m.get(b"Stm").and_then(Object::as_ref);
            (pg == Some(target) && stm == stream.map(|s| s.0)).then(|| m.int(b"MCID")).flatten()
        }
        _ => None,
    }
}

/// Clean the elements owning `changed` marked content on `page`; returns how many changed.
pub(crate) fn clean(
    doc: &mut Document,
    page: ObjRef,
    stream: Option<(ObjRef, ObjRef)>,
    changed: &HashSet<i64>,
    empty: &HashSet<i64>,
    removed: &[ObjRef],
) -> Result<usize, pdfcraft_cos::CosError> {
    if changed.is_empty() && stream.is_none() && removed.is_empty() {
        return Ok(0);
    }
    let Some(root) = doc
        .root()
        .and_then(|r| doc.get(r).as_dict().cloned())
        .and_then(|c| c.get(b"StructTreeRoot").map(|s| doc.resolve(s)).and_then(|s| s.as_dict().cloned()))
    else {
        return Ok(0);
    };
    // OBJR children belong to annotations, independent of marked-content IDs.
    let removed_child = |doc: &Document, child: &Object| {
        !removed.is_empty()
            && doc
                .resolve(child)
                .as_dict()
                .is_some_and(|d| d.name(b"Type") == Some(b"OBJR") && d.reference(b"Obj").is_some_and(|r| removed.contains(&r)))
    };
    // Indirect elements with the page they inherit.
    let mut todo: Vec<(Object, Option<ObjRef>)> = root.get(b"K").map(|k| vec![(k.clone(), None)]).unwrap_or_default();
    let mut seen = HashSet::new();
    let mut order = Vec::new();
    let mut emptied = HashSet::new();
    let mut hits: Vec<(ObjRef, Dict, Option<ObjRef>, bool)> = Vec::new();
    while let Some((k, pg)) = todo.pop() {
        match k {
            Object::Array(a) => todo.extend(a.into_iter().map(|x| (x, pg))),
            Object::Ref(r) => {
                if !seen.insert(r) || seen.len() > 2_000_000 {
                    continue;
                }
                let object = doc.get(r);
                if let Object::Array(a) = &*object {
                    todo.extend(a.iter().cloned().map(|x| (x, pg)));
                    continue;
                }
                let Some(d) = object.as_dict().cloned() else { continue };
                if !d.contains(b"S") {
                    continue;
                }
                order.push(r);
                let pg = d.get(b"Pg").and_then(Object::as_ref).or(pg);
                let kids: Vec<Object> = match d.get(b"K").map(|k| doc.resolve(k)) {
                    Some(o) => match &*o {
                        Object::Array(a) => a.clone(),
                        _ => d.get(b"K").cloned().into_iter().collect(),
                    },
                    None => Vec::new(),
                };
                let sensitive = kids.iter().any(|x| removed_child(doc, x) || mcid_of(doc, x, pg, page, stream).is_some_and(|m| changed.contains(&m)));
                let remap = stream.is_some() && kids.iter().any(|x| mcid_of(doc, x, pg, page, stream).is_some());
                if sensitive || remap {
                    hits.push((r, d.clone(), pg, sensitive));
                }
                todo.extend(kids.into_iter().map(|x| (x, pg)));
            }
            _ => {}
        }
    }
    let mut n = 0;
    for (r, d, pg, sensitive) in hits {
        let kids = d.get(b"K").map(|k| doc.resolve(k));
        let array = kids.as_ref().is_some_and(|k| matches!(&**k, Object::Array(_)));
        let list = match kids.as_deref() {
            Some(Object::Array(a)) => a.clone(),
            Some(_) => d.get(b"K").cloned().into_iter().collect(),
            None => Vec::new(),
        };
        let mut keep = Vec::new();
        for mut kid in list {
            let mcid = mcid_of(doc, &kid, pg, page, stream);
            if removed_child(doc, &kid) || mcid.is_some_and(|m| empty.contains(&m)) {
                continue;
            }
            if let Some((original, replacement)) = stream.filter(|_| mcid.is_some()) {
                if let Some(reference) = kid.as_ref() {
                    doc.update_dict(reference, |m| {
                        m.set(b"Stm".to_vec(), Object::Ref(replacement));
                        if m.get(b"StmOwn").and_then(Object::as_ref) == Some(original) {
                            m.set(b"StmOwn".to_vec(), Object::Ref(replacement));
                        }
                    })?;
                } else if let Object::Dict(m) = &mut kid {
                    m.set(b"Stm".to_vec(), Object::Ref(replacement));
                    if m.get(b"StmOwn").and_then(Object::as_ref) == Some(original) {
                        m.set(b"StmOwn".to_vec(), Object::Ref(replacement));
                    }
                }
            }
            keep.push(kid);
        }
        if keep.is_empty() && sensitive && stream.is_none() && removed.is_empty() && !d.contains(b"ID") {
            emptied.insert(r);
        }
        doc.update_dict(r, |e| {
            if sensitive {
                for key in [&b"Alt"[..], b"ActualText", b"E", b"T"] {
                    e.remove(key);
                }
            }
            if array {
                e.set(b"K".to_vec(), Object::Array(keep));
            } else if let Some(k) = keep.into_iter().next() {
                e.set(b"K".to_vec(), k);
            } else {
                e.remove(b"K");
            }
        })?;
        n += usize::from(sensitive && doc.get(r).as_dict() != Some(&d));
    }
    prune_branches(doc, page, &root, order, emptied)?;
    Ok(n)
}

/// Detach newly empty branches bottom-up. Keep MCID indices stable by
/// replacing entries in the page's parent array with null, never shifting
/// them. Leave ID-indexed trees and multi-level number trees in place.
fn prune_branches(
    doc: &mut Document,
    page: ObjRef,
    root: &Dict,
    order: Vec<ObjRef>,
    mut empty: HashSet<ObjRef>,
) -> Result<(), pdfcraft_cos::CosError> {
    if empty.is_empty() || root.contains(b"IDTree") {
        return Ok(());
    }
    let Some(tree) = doc.root().and_then(|r| doc.get(r).as_dict()?.reference(b"StructTreeRoot")) else { return Ok(()) };
    let mapping = if root.contains(b"ParentTree") {
        let Some(parent) = root.reference(b"ParentTree") else { return Ok(()) };
        let Some(key) = doc.get(page).as_dict().and_then(|p| p.int(b"StructParents")) else { return Ok(()) };
        let owner = doc.get(parent);
        let Some(d) = owner.as_dict().filter(|d| !d.contains(b"Kids")) else { return Ok(()) };
        let Some(nums) = d.get(b"Nums").and_then(Object::as_array) else { return Ok(()) };
        let Some(i) = nums.as_chunks::<2>().0.iter().position(|pair| pair[0].as_int() == Some(key)) else { return Ok(()) };
        let index = i * 2 + 1;
        let Some(entries) = doc.resolve(&nums[index]).as_array().cloned() else { return Ok(()) };
        Some((parent, nums.clone(), index, entries))
    } else {
        None
    };
    for r in order.into_iter().rev().chain([tree]) {
        let obj = doc.get(r);
        let Some(d) = obj.as_dict() else { continue };
        let Some(k) = d.get(b"K") else { continue };
        let detach = |v: &Object| {
            v.as_ref().is_some_and(|child| empty.contains(&child) && doc.get(child).as_dict().is_some_and(|c| c.reference(b"P") == Some(r)))
        };
        let remaining = match &*doc.resolve(k) {
            Object::Array(a) if a.iter().any(detach) => {
                let kept: Vec<_> = a.iter().filter(|v| !detach(v)).cloned().collect();
                (!kept.is_empty()).then_some(Object::Array(kept))
            }
            _ if detach(k) => None,
            _ => continue,
        };
        if remaining.is_none() && r != tree && !d.contains(b"ID") {
            empty.insert(r);
        }
        doc.update_dict(r, |d| {
            if let Some(k) = remaining {
                d.set(b"K".to_vec(), k);
            } else {
                d.remove(b"K");
            }
        })?;
    }
    if let Some((parent, mut nums, index, mut entries)) = mapping {
        for item in &mut entries {
            if item.as_ref().is_some_and(|r| empty.contains(&r)) {
                *item = Object::Null;
            }
        }
        nums[index] = Object::Array(entries);
        doc.update_dict(parent, |d| d.set(b"Nums".to_vec(), Object::Array(nums)))?;
    }
    Ok(())
}
