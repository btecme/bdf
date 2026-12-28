//! Isolate remaining drawing uses from the streams replaced during a full rewrite.
use super::{Dict, Document, HashMap, HashSet, ObjRef, Object, RedactError, Stream, image, interp, resource_source};

/// Follow auxiliary streams separately from ordinary drawing resources. A shared
/// parent never makes an attached preview, mask or alternate safe by association.
fn include_dependents(doc: &Document, retired: &mut HashSet<ObjRef>) -> Result<(), RedactError> {
    let mut queue: Vec<_> = retired.iter().copied().collect();
    while let Some(r) = queue.pop() {
        let obj = doc.get(r);
        let Some(d) = obj.as_dict() else { continue };
        let mut visit = |child| {
            if retired.insert(child) {
                queue.push(child);
            }
        };
        for key in [b"Metadata".as_slice(), b"SMask", b"Mask", b"Thumb"] {
            if let Some(child) = d.reference(key) {
                visit(child);
            }
        }
        if let Some(a) = d.get(b"Alternates") {
            let list = doc.resolve(a);
            for v in list.as_array().ok_or(RedactError::Residue(1))? {
                let alt = doc.resolve(v);
                visit(alt.as_dict().and_then(|d| d.reference(b"Image")).ok_or(RedactError::Residue(1))?);
            }
        }
        if let Some(value) = d.get(b"AP")
            && let Object::Dict(ap) = &*doc.resolve(value)
        {
            for (_, value) in ap.iter() {
                let state = doc.resolve(value);
                match &*state {
                    Object::Stream(_) => visit(value.as_ref().ok_or(RedactError::Residue(1))?),
                    Object::Dict(states) => {
                        for child in states.iter().filter_map(|(_, v)| v.as_ref()) {
                            visit(child);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

fn entries(doc: &Document, owner: &Dict) -> Option<(Dict, Dict)> {
    let res = doc.resolve(owner.get(b"Resources")?);
    let res = res.as_dict()?;
    let xo = doc.resolve(res.get(b"XObject")?);
    Some((res.clone(), xo.as_dict()?.clone()))
}

// A form can keep an entire chain of resources alive without itself being drawn.
// Build the reverse index once; pruning works from page-tree owners downwards.
fn dependencies(doc: &Document, drawings: &HashSet<ObjRef>) -> Result<HashSet<ObjRef>, RedactError> {
    let mut affected = drawings.clone();
    if drawings.is_empty() {
        return Ok(affected);
    }
    let mut parents: HashMap<ObjRef, Vec<ObjRef>> = HashMap::new();
    let mut remaining_edges = 2_000_000usize;
    for (r, obj) in doc.scan_objects_checked() {
        let obj = obj?;
        let Object::Stream(s) = &*obj else { continue };
        if let Some((_, xo)) = entries(doc, &s.dict) {
            for child in xo.iter().filter_map(|(_, v)| v.as_ref()) {
                remaining_edges = remaining_edges.checked_sub(1).ok_or(RedactError::Residue(1))?;
                parents.entry(child).or_default().push(r);
            }
        }
    }
    let mut queue: Vec<_> = drawings.iter().copied().collect();
    while let Some(r) = queue.pop() {
        for parent in parents.remove(&r).unwrap_or_default() {
            if affected.insert(parent) {
                queue.push(parent);
            }
        }
    }
    Ok(affected)
}

// Appearance streams, tiling patterns and transparency groups can use a
// private dictionary. Remove only names proven unused in that exact scope.
// An active reference outside the page drawing graph still blocks the save.
fn prune_private(doc: &mut Document, affected: &HashSet<ObjRef>, drawings: &HashSet<ObjRef>) -> Result<(), RedactError> {
    for &r in affected.difference(drawings) {
        let obj = doc.get(r);
        let Object::Stream(s) = &*obj else { continue };
        if !s.dict.get(b"Subtype").is_some_and(|v| doc.resolve(v).as_name() == Some(b"Form")) && s.dict.int(b"PatternType") != Some(1) {
            continue;
        }
        let Some((mut res, mut xo)) = entries(doc, &s.dict) else { continue };
        let Ok(data) = s.decoded_strict() else { continue };
        let Some(used) = interp::draws(doc, &[data], &xo) else { continue };
        let mut changed = false;
        for (name, _) in targets(&xo, affected) {
            if !used.contains(&name) {
                xo.remove(&name);
                changed = true;
            }
        }
        if changed {
            res.set(b"XObject".to_vec(), Object::Dict(xo));
            doc.update_dict(r, |d| d.set(b"Resources".to_vec(), Object::Dict(res)))?;
        }
    }
    Ok(())
}

#[derive(Default)]
struct Copies {
    drawings: HashMap<ObjRef, ObjRef>,
    contents: HashMap<ObjRef, ObjRef>,
    active: HashSet<ObjRef>,
}

fn strip(dict: &mut Dict) {
    for key in [b"PCAdded".as_slice(), b"Metadata", b"PieceInfo", b"Alternates", b"Thumb", b"Length"] {
        dict.remove(key);
    }
}

impl Copies {
    // Only enter through a retained Do. Resource-less forms use their caller's
    // dictionary, so their names have already been considered in that context.
    fn drawing(&mut self, doc: &mut Document, r: ObjRef, affected: &HashSet<ObjRef>, page: usize) -> Result<ObjRef, RedactError> {
        if let Some(&copy) = self.drawings.get(&r) {
            return Ok(copy);
        }
        let bad = || RedactError::Unsupported(page + 1);
        if self.active.len() >= 12 || !self.active.insert(r) {
            return Err(bad());
        }
        let obj = doc.get(r);
        let Object::Stream(s) = &*obj else { return Err(bad()) };
        let subtype = doc.resolve(s.dict.get(b"Subtype").ok_or_else(bad)?);
        let mut clean = match subtype.as_name() {
            Some(b"Image") => {
                let unsafe_image = || RedactError::UnsafeImage(page + 1);
                let mut base = s.clone();
                let mask = base.dict.remove(b"SMask");
                let mut clean = image::shared(doc, &base).ok_or_else(unsafe_image)?;
                if let Some(mask) = mask {
                    let alpha = mask.as_ref().ok_or_else(unsafe_image)?;
                    let original = doc.get(alpha);
                    let Object::Stream(m) = &*original else { return Err(unsafe_image()) };
                    if m.dict.name(b"Subtype") != Some(b"Image")
                        || m.dict.name(b"ColorSpace") != Some(b"DeviceGray")
                        || m.dict.contains(b"Matte")
                        || m.dict.contains(b"SMask")
                        || m.dict.contains(b"ImageMask")
                        || [b"Width".as_slice(), b"Height"].iter().any(|k| m.dict.int(k).is_none() || m.dict.int(k) != s.dict.int(k))
                    {
                        return Err(unsafe_image());
                    }
                    let copy = self.drawing(doc, alpha, affected, page)?;
                    clean.dict.set(b"SMask".to_vec(), Object::Ref(copy));
                }
                clean
            }
            Some(b"Form") => {
                let data = s.decoded_strict().map_err(|_| bad())?;
                let mut dict = s.dict.clone();
                if let Some((mut res, mut xo)) = entries(doc, &dict) {
                    let used = interp::draws(doc, std::slice::from_ref(&data), &xo).ok_or_else(bad)?;
                    for (name, child) in targets(&xo, affected) {
                        if used.contains(&name) {
                            let copy = self.drawing(doc, child, affected, page)?;
                            xo.set(name, Object::Ref(copy));
                        } else {
                            xo.remove(&name);
                        }
                    }
                    res.set(b"XObject".to_vec(), Object::Dict(xo));
                    dict.set(b"Resources".to_vec(), Object::Dict(res));
                }
                Stream::flate(dict, &data)
            }
            _ => return Err(bad()),
        };
        strip(&mut clean.dict);
        let new = doc.add(Object::Stream(clean));
        self.drawings.insert(r, new);
        self.active.remove(&r);
        Ok(new)
    }
}

fn targets(xo: &Dict, affected: &HashSet<ObjRef>) -> Vec<(Vec<u8>, ObjRef)> {
    xo.iter().filter_map(|(n, v)| Some((n.clone(), v.as_ref().filter(|r| affected.contains(r))?))).collect()
}

// Follow only private data, not back-links into the document or page tree.
fn private_use(doc: &Document, v: &Object, retired: &HashSet<ObjRef>, seen: &mut HashSet<ObjRef>, depth: usize) -> bool {
    if depth > 16 || seen.len() > 1024 {
        return false;
    }
    let next = |child, seen: &mut HashSet<ObjRef>| private_use(doc, child, retired, seen, depth + 1);
    match v {
        Object::Ref(r) => retired.contains(r) || (seen.insert(*r) && next(&doc.get(*r), seen)),
        Object::Dict(d) if !matches!(d.name(b"Type"), Some(b"Page" | b"Pages" | b"Catalog")) => d.iter().any(|(_, child)| next(child, seen)),
        Object::Array(a) => a.iter().any(|child| next(child, seen)),
        _ => false,
    }
}

pub(super) fn isolate(
    doc: &mut Document,
    selected: &[usize],
    drawings: &HashSet<ObjRef>,
    contents: &HashSet<ObjRef>,
    retired: &mut HashSet<ObjRef>,
    rewritten: &mut Vec<ObjRef>,
) -> Result<(), RedactError> {
    let affected = dependencies(doc, drawings)?;
    prune_private(doc, &affected, drawings)?;
    interp::unlink_doomed(doc, &affected.iter().copied().collect::<Vec<_>>())?;
    let mut copies = Copies::default();
    let mut dispatches = HashSet::new();
    let pages = pdfcraft_model::pages(doc);
    let mut holders = HashSet::new();
    for (pi, page) in pages.iter().enumerate() {
        if selected.contains(&pi) {
            continue;
        }
        let d = &page.dict;
        if let Some(value) = d.get(b"Contents") {
            let array = doc.resolve(value);
            let mut list = array.as_array().cloned().unwrap_or_else(|| vec![value.clone()]);
            let mut changed = false;
            for v in &mut list {
                let Some(r) = v.as_ref().filter(|r| contents.contains(r)) else { continue };
                if dispatches.contains(&r) {
                    continue;
                }
                if let Some(&copy) = copies.contents.get(&r) {
                    *v = Object::Ref(copy);
                    changed = true;
                    continue;
                }
                let obj = doc.get(r);
                let Object::Stream(s) = &*obj else { return Err(RedactError::Unreadable(pi + 1)) };
                let bytes = s.decoded_strict().map_err(|_| RedactError::Unreadable(pi + 1))?;
                // A single unfiltered resource dispatch has no text or image payload.
                // Keep one shared routing stream for large inherited page trees.
                let parsed = pdfcraft_content::parse(&bytes);
                if s.dict.len() == 1
                    && s.dict.contains(b"Length")
                    && parsed.skipped == 0
                    && parsed.ops.len() == 1
                    && parsed.ops[0].is("Do")
                    && parsed.ops[0].operands.len() == 1
                    && parsed.ops[0].name(0).is_some_and(|n| bytes == [b"/".as_slice(), n, b" Do"].concat())
                    && !drawings.contains(&r)
                {
                    dispatches.insert(r);
                    continue;
                }
                let copy = copies.contents.entry(r).or_insert_with(|| doc.add(Object::Stream(Stream::flate(Dict::new(), &bytes))));
                *v = Object::Ref(*copy);
                changed = true;
            }
            if changed {
                doc.update_dict(page.obj, |d| d.set(b"Contents".to_vec(), Object::Array(list)))?;
            }
        }
        let Some((mut res, mut xo)) = entries(doc, d) else { continue };
        let targets = targets(&xo, &affected);
        if targets.is_empty() {
            continue;
        }
        let holder = if doc.get(page.obj).as_dict().is_some_and(|p| p.contains(b"Resources")) {
            page.obj
        } else {
            resource_source(doc, page.obj).flatten().ok_or(RedactError::Unsupported(pi + 1))?
        };
        if !holders.insert(holder) {
            continue;
        }
        // unlink_doomed retained only names actually drawn through this holder.
        for (name, r) in targets {
            let copy = copies.drawing(doc, r, &affected, pi)?;
            xo.set(name, Object::Ref(copy));
        }
        res.set(b"XObject".to_vec(), Object::Dict(xo));
        let fresh = doc.add(Object::Dict(res));
        doc.update_dict(holder, |d| d.set(b"Resources".to_vec(), Object::Ref(fresh)))?;
    }
    // A dispatch can be sealed byte-for-byte instead of relinking every page.
    // No sharing decision exempts anything retired for a different reason.
    retired.extend(contents.difference(&dispatches).copied());
    include_dependents(doc, retired)?;
    rewritten.extend(dispatches);
    rewritten.extend(copies.drawings.into_values());
    rewritten.extend(copies.contents.into_values());
    for r in pages.iter().map(|p| p.obj).chain(doc.root()) {
        let obj = doc.get(r);
        let Some(d) = obj.as_dict() else { continue };
        for key in [b"Thumb".as_slice(), b"Metadata", b"PieceInfo"] {
            if d.get(key).is_some_and(|v| private_use(doc, v, retired, &mut HashSet::new(), 0)) {
                doc.update_dict(r, |d| {
                    d.remove(key);
                })?;
            }
        }
    }
    Ok(())
}
