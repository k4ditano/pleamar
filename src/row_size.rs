//! Measure a row without stamping it. Evaluate the prototype in its original numbering,
//! with this record's inputs in place of the first one's. Only the scratch arrays change.
use super::*;
use crate::lazy::{IdCollector, LazyProto, LazyRuntime, LazySlot, SIZE_H_PLACEHOLDER, SIZE_W_PLACEHOLDER};
use crate::scene::{Animated, Behavior, Ctx, Instr, PropId, Scene, Spring};
use std::hash::{Hash, Hasher};

#[derive(Default)]
pub(crate) struct Plan {
    binds: Vec<usize>,
    texts: Vec<usize>,
    props: Vec<u32>,
    facts: Vec<u32>,
    words: Vec<u32>,
    /// What sets each property of the prototype the size may come from (`Pull`).
    by: std::collections::HashMap<u32, From>,
    /// Those that a text's measure may change: the dear ones, read last.
    dear: std::collections::HashSet<u32>,
    /// Two of its lengths read each other: worked out the whole way (`settle`).
    looped: bool,
}

/// Where a property of a row being measured comes from.
#[derive(Clone, Copy)]
enum From {
    /// That behavior.
    Rule(usize),
    /// The measure of that text (an instruction of the prototype).
    Text(usize),
}

/// The prototype a row is measured by, and the sites in it: all that is read of it here comes from
/// this, and what is stamped for the row is without what it hides (`lazy_cut`, `SlotState::text_sizes`
/// is by this one's numbering).
fn measured_proto(scene: &Scene, proto: u32) -> (&LazyProto, &[LazySlot]) {
    (scene.lazy.whole(proto), scene.lazy.nested.get(&proto).map_or(&[][..], Vec::as_slice))
}

impl Plan {
    fn new(p: &LazyProto, sites: &[LazySlot]) -> Self {
        let mut ids = IdCollector::default();
        let mut plan = Plan::default();
        ids.props.extend([SIZE_W_PLACEHOLDER.0, SIZE_H_PLACEHOLDER.0]);
        for s in sites {
            ids.expr(&s.when);
            ids.opt(&s.selector);
            if let Some(t) = s.text_selector { ids.texts.insert(t.0); }
        }
        // Follow only the inputs of the two lengths. In particular a spinning icon,
        // a hover and the clock do not make a whole conversation measure again.
        loop {
            let before = ids.props.len();
            plan.binds.clear();
            plan.texts.clear();
            for (i, b) in p.behaviors.iter().enumerate().rev() {
                let read = match b {
                    Behavior::Bind { prop, .. } | Behavior::Follow { prop, .. } => ids.props.contains(&prop.0),
                    Behavior::Places { at, .. } => at.iter().any(|a| ids.props.contains(&a.0)),
                    _ => false,
                };
                if read {
                    plan.binds.push(i);
                    ids.behavior(b);
                }
            }
            for (i, instr) in p.instrs.iter().enumerate() {
                if let Instr::Text { content, style, width, measure: Some((w, h)), .. } = instr
                    && (ids.props.contains(&w.0) || ids.props.contains(&h.0))
                {
                    plan.texts.push(i);
                    ids.content(content);
                    ids.opt_kid(width);
                    ids.opt(&style.size);
                    ids.opt(&style.lines_of);
                    ids.opt(&style.weight_of);
                    if let Some(t) = style.family_from { ids.texts.insert(t.0); }
                    for m in &style.marks { ids.expr(&m.from); ids.expr(&m.to); }
                }
            }
            if before == ids.props.len() { break; }
        }
        plan.binds.reverse();
        for &i in &plan.texts {
            if let Instr::Text { measure: Some((w, h)), .. } = &p.instrs[i] {
                plan.by.extend([(w.0, From::Text(i)), (h.0, From::Text(i))]);
            }
        }
        for &i in &plan.binds {
            match &p.behaviors[i] {
                Behavior::Bind { prop, .. } | Behavior::Follow { prop, .. } => { plan.by.insert(prop.0, From::Rule(i)); }
                Behavior::Places { at, .. } => plan.by.extend(at.iter().map(|a| (a.0, From::Rule(i)))),
                _ => {}
            }
        }
        plan.dear.extend(plan.by.iter().filter(|b| matches!(b.1, From::Text(_))).map(|b| *b.0));
        let reads: Vec<(Vec<u32>, std::collections::HashSet<u32>)> = plan.binds.iter().map(|&i| {
            let mut read = IdCollector::default();
            read.behavior(&p.behaviors[i]);
            let sets: Vec<u32> = match &p.behaviors[i] {
                Behavior::Bind { prop, .. } | Behavior::Follow { prop, .. } => vec![prop.0],
                Behavior::Places { at, .. } => at.iter().map(|p| p.0).collect(),
                _ => Vec::new(),
            };
            for s in &sets { read.props.remove(s); }
            (sets, read.props)
        }).collect();
        loop {
            let before = plan.dear.len();
            for (sets, read) in &reads {
                if read.iter().any(|r| plan.dear.contains(r)) { plan.dear.extend(sets); }
            }
            if plan.dear.len() == before { break; }
        }
        plan.props = ids.props.into_iter().filter(|&i| (i as usize) < p.src_props).collect();
        plan.facts = ids.facts.into_iter().filter(|&i| (i as usize) < p.src_facts).collect();
        plan.words = ids.texts.into_iter().collect();
        plan
    }

    fn key(&self, slot: &LazySlot, props: &[Animated], facts: &[f32], words: &[String]) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        for &i in &self.props { h.write_u32(props[mapped(&slot.row_props, i)].x.to_bits()); }
        for &i in &self.facts { h.write_u32(facts[mapped(&slot.row_facts, i)].to_bits()); }
        for &i in &self.words { words.get(mapped(&slot.row_texts, i)).hash(&mut h); }
        h.finish()
    }

    fn settle(&self, p: &LazyProto, props: &mut [Animated], facts: &[f32]) -> [f32; 2] {
        let mut size = [0.0; 2];
        for _ in 0..6 {
            let mut changed = false;
            for &i in &self.binds {
                match &p.behaviors[i] {
                    Behavior::Bind { prop, to } | Behavior::Follow { prop, to } => {
                        let v = to.eval(Ctx { props, facts, seen: None });
                        match *prop {
                            SIZE_W_PLACEHOLDER => size[0] = v,
                            SIZE_H_PLACEHOLDER => size[1] = v,
                            PropId(k) => {
                                let a = &mut props[k as usize];
                                changed |= a.x != v;
                                a.set(v);
                            }
                        }
                    }
                    Behavior::Places { places, lengths, start, at } => {
                        crate::scene::run_places(places, lengths, start, at, props, facts, |_| {});
                        for id in at {
                            let a = &mut props[id.0 as usize];
                            changed |= a.x != a.target;
                            a.settle();
                        }
                    }
                    _ => {}
                }
            }
            if !changed { break; }
        }
        size
    }
}

/// What a property of the row being measured is: not looked at, being worked out, known, or worked
/// out with a text that has not come.
const UNKNOWN: u8 = 0;
const WORKING: u8 = 1;
const KNOWN: u8 = 2;
const UNSURE: u8 = 3;
/// How many expressions one inside another a row is worked out with (the render's stack is 2 MB);
/// one that goes deeper is worked out the whole way.
const DEEP: u32 = 600;

/// Room to measure a row in, the same for all of them: its properties and facts in the prototype's
/// numbering, each put there the first time it is read. (Copied whole for each kind of row, the
/// host's 37 000 properties were a good part of measuring.)
#[derive(Default)]
pub(crate) struct Scratch {
    props: Vec<Animated>,
    facts: Vec<f32>,
    /// For which row each is there, and how it stands (`UNKNOWN`…).
    prop_for: Vec<(u32, u8)>,
    fact_for: Vec<u32>,
    row: u32,
    /// By a unit's prototype (`proto_size_hint`).
    hints: std::collections::HashMap<u32, Hint>,
    hint_room: (Vec<Animated>, Vec<f32>),
    /// The rows that wait for a text, what their records said and the texts: until those come there
    /// is nothing to work out again.
    waits: std::collections::HashMap<usize, (u64, Vec<crate::text::LayoutKey>)>,
    /// The texts each row measured shows, and whether they were asked for since it came within
    /// `AHEAD_SCREENS` (`ask_ahead`).
    words: std::collections::HashMap<usize, (bool, Vec<crate::text::LayoutKey>)>,
}

/// Works out the size of one row from its two lengths back: a property is worked out when something
/// reads it. What is multiplied by a 0 —a `show:` that does not hold— is not read, nor is the side a
/// condition does not take: a row's hidden groups, hundreds of texts of them, cost nothing.
struct Pull<'a> {
    p: &'a LazyProto,
    plan: &'a Plan,
    slot: &'a LazySlot,
    host: &'a [Animated],
    host_facts: &'a [f32],
    texts: &'a [String],
    letters: &'a mut crate::text::Texts,
    at: &'a mut Scratch,
    /// The texts are needed for this frame.
    needed: bool,
    /// What was just read depends on a text that is not here.
    unsure: bool,
    /// The texts asked for that are not here, and the measures of those that are (by place in the prototype's own).
    missing: Vec<crate::text::LayoutKey>,
    here: Vec<crate::text::LayoutKey>,
    sizes: Vec<(usize, f32)>,
    depth: u32,
    looped: bool,
}

impl Pull<'_> {
    fn begin(&mut self) {
        let n = self.p.src_props + self.p.props.len();
        if self.at.props.len() < n {
            self.at.props.resize_with(n, || Animated::at(0.0, Spring::INSTANT));
            self.at.prop_for.resize(n, (0, UNKNOWN));
        }
        let n = self.p.src_facts + self.p.facts.len();
        if self.at.facts.len() < n {
            self.at.facts.resize(n, 0.0);
            self.at.fact_for.resize(n, 0);
        }
        self.at.row = self.at.row.wrapping_add(1);
        if self.at.row == 0 {
            self.at.prop_for.fill((0, UNKNOWN));
            self.at.fact_for.fill(0);
            self.at.row = 1;
        }
    }

    /// A property of the row as it starts: the record's, or the prototype's own.
    fn starts(&self, i: u32) -> Animated {
        let k = i as usize;
        if self.at.prop_for.get(k) == Some(&(self.at.row, KNOWN)) { return self.at.props[k].clone(); }
        match k.checked_sub(self.p.src_props) {
            Some(own) => Animated::at(self.p.props.get(own).map_or(0.0, |p| p.1), Spring::INSTANT),
            None => self.host[mapped(&self.slot.row_props, i)].clone(),
        }
    }

    fn put(&mut self, i: u32, v: f32, how: u8) {
        self.at.props[i as usize].set(v);
        self.at.prop_for[i as usize] = (self.at.row, how);
    }

    fn fact(&mut self, i: u32) -> f32 {
        let k = i as usize;
        if self.at.fact_for[k] != self.at.row {
            self.at.fact_for[k] = self.at.row;
            self.at.facts[k] = match k.checked_sub(self.p.src_facts) {
                Some(own) => self.p.facts[own].1,
                None => self.host_facts[mapped(&self.slot.row_facts, i)],
            };
        }
        self.at.facts[k]
    }

    fn prop(&mut self, i: u32) -> f32 {
        let k = i as usize;
        match self.at.prop_for[k] {
            (row, KNOWN) if row == self.at.row => return self.at.props[k].x,
            (row, UNSURE) if row == self.at.row => {
                self.unsure = true;
                return self.at.props[k].x;
            }
            (row, WORKING) if row == self.at.row => {
                self.looped = true;
                return self.at.props[k].x;
            }
            _ => {}
        }
        self.at.props[k] = self.starts(i);
        let Some(&from) = self.plan.by.get(&i) else {
            self.at.prop_for[k] = (self.at.row, KNOWN);
            return self.at.props[k].x;
        };
        if self.looped || self.depth > DEEP {
            self.looped = true;
            return self.at.props[k].x;
        }
        self.at.prop_for[k] = (self.at.row, WORKING);
        self.depth += 1;
        let before = std::mem::take(&mut self.unsure);
        let p = self.p;
        match from {
            From::Text(j) => self.text(j),
            From::Rule(b) => match &p.behaviors[b] {
                Behavior::Places { places, lengths, start, at } => {
                    for a in at { self.at.prop_for[a.0 as usize] = (self.at.row, WORKING); }
                    for e in places.iter().chain(lengths.iter()).chain([&**start]) { self.value(e); }
                    crate::scene::run_places(places, lengths, start, at, &mut self.at.props, &self.at.facts, |_| {});
                    let how = if self.unsure { UNSURE } else { KNOWN };
                    for a in at { self.at.prop_for[a.0 as usize] = (self.at.row, how); }
                }
                Behavior::Bind { to, .. } | Behavior::Follow { to, .. } => {
                    let v = self.value(to);
                    self.put(i, v, if self.unsure { UNSURE } else { KNOWN });
                }
                _ => {}
            },
        }
        self.depth -= 1;
        self.unsure |= before;
        self.at.props[k].x
    }

    /// A text's two lengths.
    fn text(&mut self, j: usize) {
        let p = self.p;
        let instr = &p.instrs[j];
        let Instr::Text { content, style, width, measure: Some((w, h)), .. } = instr else { return };
        self.content(content);
        if let Some(e) = width { self.kid(e); }
        for e in [&style.size, &style.lines_of, &style.weight_of].into_iter().flatten() { self.value(e); }
        for m in &style.marks { self.value(&m.from); self.value(&m.to); }
        // (As wide as another that has not come: it would be asked for at a width it will not have.)
        let mut here = None;
        if !self.unsure {
            let key = crate::gpu::measured_key(instr, Ctx { props: &self.at.props, facts: &self.at.facts, seen: None }, self.texts);
            here = self.letters.measure(key.clone(), self.needed);
            if here.is_none() { self.missing.push(key); } else { self.here.push(key); }
        }
        let how = if here.is_some() { KNOWN } else { UNSURE };
        self.unsure |= here.is_none();
        for (id, v) in [(*w, here.map(|s| s.0)), (*h, here.map(|s| s.1))] {
            let own = (id.0 as usize).checked_sub(p.src_props);
            let v = v.unwrap_or_else(|| own.map_or(0.0, |k| p.props[k].1));
            self.put(id.0, v, how);
            if let Some(k) = own.filter(|_| here.is_some()) { self.sizes.push((k, v)); }
        }
    }

    fn content(&mut self, c: &crate::scene::Content) {
        use crate::scene::Content::*;
        match c {
            Literal(_) | Live(_) => {}
            other => {
                let mut ids = IdCollector::default();
                ids.content(other);
                for i in ids.props { self.prop(i); }
                for i in ids.facts { self.fact(i); }
            }
        }
    }

    fn kid(&mut self, k: &crate::scene::Kid) -> f32 {
        match k.get() {
            crate::scene::KidRef::Leaf(e) => self.value(&e),
            crate::scene::KidRef::Tree(e) => {
                self.depth += 1;
                let v = self.value(e);
                self.depth -= 1;
                v
            }
        }
    }

    /// Whether working it out surely asks for no text.
    fn cheap(&self, k: &crate::scene::Kid, deep: u32) -> bool {
        use crate::scene::Expr::*;
        let of = |e: &Expr| match e {
            K(_) | H(_) => true,
            P(p) | Vel(p) | Target(p) => !self.plan.dear.contains(&p.0),
            _ if deep == 0 => false,
            Abs(a) | Floor(a) | Ceil(a) | Not(a) | Smoothstep(_, _, a) => self.cheap(a, deep - 1),
            Add(a, b) | Sub(a, b) | Mul(a, b) | Div(a, b) | Min(a, b) | Max(a, b) | Gt(a, b) | And(a, b) | Or(a, b) => self.cheap(a, deep - 1) && self.cheap(b, deep - 1),
            _ => false,
        };
        match k.get() {
            crate::scene::KidRef::Leaf(e) => of(&e),
            crate::scene::KidRef::Tree(e) => of(e),
        }
    }

    /// `Expr::eval`, reading as little as it can.
    fn value(&mut self, e: &Expr) -> f32 {
        use crate::scene::Expr::*;
        match e {
            K(v) => *v,
            P(p) => self.prop(p.0),
            Vel(p) => { self.prop(p.0); self.at.props[p.0 as usize].v }
            Target(p) => { self.prop(p.0); self.at.props[p.0 as usize].target }
            H(h) => self.fact(h.0),
            Add(a, b) => self.kid(a) + self.kid(b),
            Sub(a, b) => self.kid(a) - self.kid(b),
            Div(a, b) => self.kid(a) / self.kid(b),
            Min(a, b) => self.kid(a).min(self.kid(b)),
            Max(a, b) => self.kid(a).max(self.kid(b)),
            Gt(a, b) => (self.kid(a) > self.kid(b)) as u8 as f32,
            And(a, b) => (self.kid(a) > 0.5 && self.kid(b) > 0.5) as u8 as f32,
            Or(a, b) => (self.kid(a) > 0.5 || self.kid(b) > 0.5) as u8 as f32,
            Not(a) => (self.kid(a) <= 0.5) as u8 as f32,
            Abs(a) => self.kid(a).abs(),
            Mul(a, b) => {
                // Whether it is there is written on either side: the one that asks for no text first.
                let (first, then) = if !self.cheap(a, 4) && self.cheap(b, 4) { (b, a) } else { (a, b) };
                let v = self.kid(first);
                if v == 0.0 { 0.0 } else { v * self.kid(then) }
            }
            Mix(a, b, t) => match self.kid(t) {
                0.0 => self.kid(a),
                1.0 => self.kid(b),
                t => {
                    let a = self.kid(a);
                    a + (self.kid(b) - a) * t
                }
            },
            Pick(i, options) => {
                let i = self.kid(i);
                options.get(crate::scene::pick_index(i, options.len())).map_or(0.0, |e| self.value(e))
            }
            other => {
                let (mut props, mut facts) = (Vec::new(), Vec::new());
                other.inputs(&mut props, &mut facts);
                for i in props { self.prop(i); }
                for i in facts { self.fact(i); }
                other.eval(Ctx { props: &self.at.props, facts: &self.at.facts, seen: None })
            }
        }
    }

    /// The size of the row, by the last of its rules that says each length.
    fn size(&mut self) -> [f32; 2] {
        [self.length(SIZE_W_PLACEHOLDER), self.length(SIZE_H_PLACEHOLDER)]
    }

    fn length(&mut self, id: PropId) -> f32 {
        let Some(&From::Rule(b)) = self.plan.by.get(&id.0) else { return 0.0 };
        let p = self.p;
        match &p.behaviors[b] {
            Behavior::Bind { to, .. } | Behavior::Follow { to, .. } => self.value(to),
            _ => 0.0,
        }
    }

    /// Puts what `e` reads as it starts, for something worked out before any rule of the row ran.
    fn as_it_starts(&mut self, e: &Expr) {
        let (mut props, mut facts) = (Vec::new(), Vec::new());
        e.inputs(&mut props, &mut facts);
        for i in facts { self.fact(i); }
        for i in props {
            let k = i as usize;
            if self.at.prop_for[k] == (self.at.row, KNOWN) { continue; }
            self.at.props[k] = self.starts(i);
        }
    }

    /// The sizes of the row's pieces, before anything else reads them.
    fn sites(&mut self, scene: &Scene, rt: &LazyRuntime, row: usize, sites: &[LazySlot]) {
        for (ordinal, site) in sites.iter().enumerate() {
            self.as_it_starts(&site.when);
            if let Some(e) = &site.selector { self.as_it_starts(e); }
            let size = site_size(scene, rt, row, site, ordinal as u32, self);
            for (id, v) in [(site.size_w, size[0]), (site.size_h, size[1])] {
                if (id.0 as usize) < self.at.props.len() && !self.plan.by.contains_key(&id.0) {
                    self.at.props[id.0 as usize] = Animated::at(v, Spring::INSTANT);
                    self.at.prop_for[id.0 as usize] = (self.at.row, KNOWN);
                }
            }
        }
    }
}

/// The size a row has and the measures of its texts, worked out as it always was: every rule and
/// every text of the prototype, shown or not, until nothing changes. For a row whose lengths read
/// each other, and to check `Pull` (`PLEAMAR_CHECK_SHORTCUTS`). What is missing goes in `missing`.
#[allow(clippy::too_many_arguments)]
fn whole_way(p: &LazyProto, plan: &Plan, slot: &LazySlot, at: &Scratch, sites: &[LazySlot], host: &[Animated], host_facts: &[f32], texts: &[String],
             letters: &mut crate::text::Texts, needed: bool, missing: &mut Vec<crate::text::LayoutKey>) -> ([f32; 2], Vec<(usize, f32)>) {
    let mut ps = host[..p.src_props].to_vec();
    ps.extend(p.props.iter().map(|&(_, v, s)| Animated::at(v, s)));
    let mut fs = host_facts[..p.src_facts].to_vec();
    fs.extend(p.facts.iter().map(|&(_, v)| v));
    for &(a, b) in &slot.row_props { ps[a as usize] = host[b as usize].clone(); }
    for &(a, b) in &slot.row_facts { fs[a as usize] = host_facts[b as usize]; }
    for id in sites.iter().flat_map(|s| [s.size_w, s.size_h]) {
        if let (Some(a), Some(b)) = (ps.get_mut(id.0 as usize), at.props.get(id.0 as usize)) { *a = b.clone(); }
    }
    let mut size = plan.settle(p, &mut ps, &fs);
    for _ in 0..4 {
        let mut again = false;
        missing.clear();
        for &j in &plan.texts {
            let instr = &p.instrs[j];
            let Instr::Text { measure: Some((w, h)), .. } = instr else { continue };
            let k = crate::gpu::measured_key(instr, Ctx { props: &ps, facts: &fs, seen: None }, texts);
            if let Some((x, y)) = letters.measure(k.clone(), needed) {
                for (id, v) in [(*w, x), (*h, y)] {
                    let a = &mut ps[id.0 as usize];
                    again |= a.x != v;
                    a.set(v);
                }
            } else {
                missing.push(k);
            }
        }
        if !again { break; }
        size = plan.settle(p, &mut ps, &fs);
    }
    let ids = plan.texts.iter().filter_map(|&j| if let Instr::Text { measure: Some((w, h)), .. } = &p.instrs[j] { Some([*w, *h]) } else { None });
    let sizes = ids.flatten().filter_map(|id| Some(((id.0 as usize).checked_sub(p.src_props)?, ps[id.0 as usize].x))).collect();
    (size, sizes)
}

/// What a unit's own `size:` reads, kept: the last rule that says each length, their inputs, and
/// room for them in the unit's numbering.
#[derive(Default)]
struct Hint {
    rules: [Option<usize>; 2],
    props: Vec<u32>,
    facts: Vec<u32>,
}

/// The size a unit's prototype gives by its own `size:` at its written values, with the site's
/// arguments, before any instance is stamped: for a content-driven height it is 0 (nothing laid out).
/// `ps` and `fs`: the row's, as they start.
fn proto_size_hint(p: &LazyProto, proto: u32, row_props: &[(u32, u32)], row_facts: &[(u32, u32)], row: &mut Pull) -> Option<[f32; 2]> {
    let hint = row.at.hints.remove(&proto).unwrap_or_else(|| {
        let mut h = Hint::default();
        for (k, b) in p.behaviors.iter().enumerate() {
            match b {
                Behavior::Bind { prop: SIZE_W_PLACEHOLDER, .. } => h.rules[0] = Some(k),
                Behavior::Bind { prop: SIZE_H_PLACEHOLDER, .. } => h.rules[1] = Some(k),
                _ => {}
            }
        }
        for k in h.rules.into_iter().flatten() {
            if let Behavior::Bind { to, .. } = &p.behaviors[k] { to.inputs(&mut h.props, &mut h.facts); }
        }
        h
    });
    let (mut ps, mut fs) = std::mem::take(&mut row.at.hint_room);
    // Its own come after those it was read with: the row's, for a branch of it.
    for &i in &hint.props {
        let k = i as usize;
        if ps.len() <= k { ps.resize_with(k + 1, || Animated::at(0.0, Spring::INSTANT)); }
        // (What maps to its own too: the site's argument over the value written.)
        let given = row_props.binary_search_by_key(&i, |a| a.0).ok().map(|n| row_props[n].1);
        ps[k] = match k.checked_sub(p.src_props) {
            Some(own) if given.is_none() => p.props.get(own).map_or(Animated::at(0.0, Spring::INSTANT), |&(_, v, s)| Animated::at(v, s)),
            _ => row.starts(given.unwrap_or(i)),
        };
    }
    for &i in &hint.facts {
        let k = i as usize;
        if fs.len() <= k { fs.resize(k + 1, 0.0); }
        let given = row_facts.binary_search_by_key(&i, |a| a.0).ok().map(|n| row_facts[n].1);
        fs[k] = match k.checked_sub(p.src_facts) {
            Some(own) if given.is_none() => p.facts.get(own).map_or(0.0, |f| f.1),
            _ => { let i = given.unwrap_or(i); if (i as usize) < row.p.src_facts + row.p.facts.len() { row.fact(i) } else { 0.0 } }
        };
    }
    let mut size = [0.0f32; 2];
    for (v, k) in size.iter_mut().zip(hint.rules) {
        if let Some(Behavior::Bind { to, .. }) = k.map(|k| &p.behaviors[k]) {
            *v = to.eval(Ctx { props: &ps, facts: &fs, seen: None });
        }
    }
    let found = hint.rules.iter().any(Option::is_some);
    row.at.hint_room = (ps, fs);
    row.at.hints.insert(proto, hint);
    found.then_some(size)
}

/// What one go at measuring did.
#[derive(Default)]
pub(super) struct Done {
    /// A height changed.
    pub resized: bool,
    /// A row out of sight changed its height: its list must not travel for it.
    pub rest_resized: bool,
    /// A text of a row that is needed now is still being shaped: try again once it is here.
    pub waiting: bool,
    /// Rows out of sight are left for the next rounds.
    pub left: bool,
}

/// `PLEAMAR_LAZY_ROWS_SLOWLY`: in a film too, what is out of sight is measured over the rounds (tests).
pub(super) static SLOWLY: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| std::env::var_os("PLEAMAR_LAZY_ROWS_SLOWLY").is_some());

/// What a round may take to measure rows that are out of sight.
const REST: Duration = Duration::from_millis(3);
/// The texts of rows out of sight being shaped at once: the ones in sight wait behind them.
const REST_SHAPING: usize = 8;
/// And while the wheel turns, only to ask for the texts of those this many screens around.
const AHEAD: Duration = Duration::from_millis(1);
const AHEAD_SCREENS: f32 = 4.0;

/// Measures the rows that are not stamped and whose size is not known for what their record says
/// now. At rest there is none, and a round only compares each row's key.
///
/// What is needed now is exact before it is drawn: the rows near the view, and, for a list never
/// placed, as many as fill it from where it starts (its end, while it sticks there). In a list that
/// holds what is seen where it is (`keep:`, or `stick:` at its end) the others are placed with a
/// guess, the mean of those measured, and measured over the next rounds (`rest`), a few
/// milliseconds each, nearest first: opening a conversation does not wait for all of it. A list
/// without either would move under the eyes, so all its rows are measured at once; so are they
/// with `whole` (a film does not depend on how fast the machine is). While the wheel turns
/// (`turning`) those out of sight wait, with their texts asked for.
#[allow(clippy::too_many_arguments)]
pub(super) fn measure(scene: &Scene, rt: &mut LazyRuntime, props: &mut Props, facts: &mut Facts, texts: &mut Said,
                      letters: &mut crate::text::Texts, readers: &mut Readers, rest: bool, turning: bool, whole: bool) -> Done {
    let mut out = Done::default();
    if !scene.lazy.slots.iter().any(|s| s.row) {
        return out;
    }
    let scale = letters.scale().to_bits();
    rt.measure_scale = Some(scale);
    // Every one had its size and nothing their sizes read was written since: there it ends, without
    // reading the words of a hundred and fifty records, which standing still was 40 % of ola's CPU.
    let as_now = (rt.generation, texts.said, scale);
    {
        let LazyRuntime { rows_read, rows_written, .. } = rt;
        let mut moved = false;
        for k in 0..2 {
            if k == 0 { props.take_written(LOOK_ROWS, rows_written); } else { facts.take_written(FLOOK_ROWS, rows_written); }
            moved |= rows_read.as_ref().is_none_or(|r| {
                let bits = if k == 0 { &r.0 } else { &r.1 };
                rows_written.iter().any(|&i| bits.get(i as usize >> 6).is_some_and(|w| w & (1 << (i & 63)) != 0))
            });
        }
        if !moved && rt.rows_sized == Some(as_now) {
            return out;
        }
        rt.rows_sized = None;
    }
    let facts: &[f32] = facts;
    let texts: &mut [String] = &mut texts.all;
    let c = Ctx { props, facts, seen: None };
    struct Row { slot: usize, key: u64, list: Option<u32>, near: bool, far: f32, guess: bool }
    let mut rows: Vec<Row> = Vec::new();
    for (i, slot) in scene.lazy.slots.iter().enumerate() {
        if !slot.row || rt.slots[i].block.is_some() {
            continue;
        }
        // (What it measured stays: the record that comes back says the same, and any other, its key.)
        if slot.present.as_ref().is_some_and(|e| !e.is_true(c)) {
            continue;
        }
        let near = slot.when.is_true(c);
        if !rest && !near {
            continue;
        }
        let (p, sites) = measured_proto(scene, slot.proto);
        let key = rt.plans.entry(slot.proto).or_insert_with(|| Plan::new(p, sites)).key(slot, props, facts, texts) ^ u64::from(scale);
        if rt.slots[i].measured == Some(key) {
            continue;
        }
        let list = slot.row_scroll.map(|s| s.0);
        let at_end = list.is_some_and(|s| rt.stick_scrolls.get(&s).is_some_and(|f| facts[f.0 as usize] > 0.5));
        let holds = at_end || list.is_some_and(|s| rt.keep_scrolls.contains(&s));
        let placed = list.is_none_or(|s| rt.placed_lists.contains(&s));
        // Not placed yet, the rows come in the order of their records.
        let far = match (placed, &slot.row_at, slot.row_scroll) {
            (true, Some(at), Some(s)) => (at.eval(c) - props[s.0 as usize].x).abs(),
            _ if at_end => -(i as f32),
            _ => i as f32,
        };
        rows.push(Row { slot: i, key, list, near: near && placed, far, guess: holds && !whole });
    }
    if rows.is_empty() {
        if rest {
            rt.rows_sized = Some(as_now);
            if rt.rows_read.is_none() {
                rt.rows_read = Some(rows_read(scene, &mut rt.plans));
            }
        }
        return out;
    }
    // The pieces stamped now say how tall their kind is.
    for (slot, st) in scene.lazy.slots.iter().zip(&rt.slots) {
        if let (Some(_), Some(_), Some(proto), false) = (st.parent, &st.block, st.proto, slot.part) {
            rt.last_sizes.insert(proto, [props[slot.size_w.0 as usize].x, props[slot.size_h.0 as usize].x]);
        }
    }
    rows.sort_by(|a, b| b.near.cmp(&a.near).then(a.far.total_cmp(&b.far)));
    // What each list still has to fill before its first frame: what it shows and a screen around.
    let mut fill: std::collections::HashMap<u32, f32> = Default::default();
    for r in &rows {
        if let Some(l) = r.list && !rt.placed_lists.contains(&l) {
            fill.entry(l).or_insert_with(|| scene.lazy.slots[r.slot].row_seen.as_ref().map_or(0.0, |e| e.eval(c).max(1.0) * 2.0));
        }
    }
    // The mean of the rows measured, by prototype: the guess for the others.
    let mut mean: std::collections::HashMap<u32, (f32, f32, f32)> = Default::default();
    for (slot, st) in scene.lazy.slots.iter().zip(&rt.slots) {
        if slot.row && st.measured.is_some() {
            if let Some(f) = slot.row_scroll.and_then(|s| fill.get_mut(&s.0)) {
                *f -= props[slot.size_h.0 as usize].x;
            }
            let m = mean.entry(slot.proto).or_default();
            *m = (m.0 + 1.0, props[slot.size_w.0 as usize].x, m.2 + props[slot.size_h.0 as usize].x);
        }
    }

    letters.need_anew();
    // (A round that brought rows, or that measures those in sight, has enough with that.)
    let mut calm = !rest || std::mem::replace(&mut rt.rows_calm, rt.generation) == rt.generation;
    let started = std::time::Instant::now();
    let mut scratch = std::mem::take(&mut rt.scratch);
    static CHECK: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| std::env::var_os("PLEAMAR_CHECK_SHORTCUTS").is_some());
    let check = *CHECK;
    let mut shaping = 0;
    let mut guessed = Vec::new();
    for r in &rows {
        let slot = &scene.lazy.slots[r.slot];
        let filling = r.list.is_some_and(|l| fill.get(&l).is_some_and(|f| *f > 0.0));
        let now = r.near || filling || !r.guess;
        // While the wheel turns, the texts of the rows it is coming to are asked for, once, and
        // their heights are left for when it is their turn: by then nobody waits for the workshop.
        calm &= !now;
        let ahead = turning && rest && calm && rt.slots[r.slot].asked != Some(r.key)
            && slot.row_seen.as_ref().is_some_and(|e| r.far < AHEAD_SCREENS * e.eval(Ctx { props, facts, seen: None }));
        if !now && (out.waiting || !rest || (turning && !ahead) || shaping >= REST_SHAPING || started.elapsed() >= if ahead { AHEAD } else { REST }) {
            out.left = true;
            if !rt.slots[r.slot].sized { guessed.push(r.slot); }
            continue;
        }
        // The texts it waited for: while they are on their way there is nothing to work out again.
        if let Some((key, missing)) = scratch.waits.get(&r.slot) && *key == r.key && !ahead {
            let mut waits = false;
            for k in missing {
                if letters.on_its_way(k) {
                    letters.measure(k.clone(), now);
                    waits = true;
                }
            }
            if waits {
                if now { out.waiting = true; } else { out.left = true; shaping += 1; }
                if !rt.slots[r.slot].sized { guessed.push(r.slot); }
                if let Some(f) = r.list.and_then(|l| fill.get_mut(&l)) { *f -= 40.0; }
                continue;
            }
        }
        let (p, sites) = measured_proto(scene, slot.proto);
        let plan = &rt.plans[&slot.proto];
        // Its record's words, where the prototype reads the first one's; put back below.
        for &(a, b) in &slot.row_texts { texts.swap(a as usize, b as usize); }
        let mut pull = Pull { p, plan, slot, host: props, host_facts: facts, texts, letters, at: &mut scratch, needed: now, unsure: false, missing: Vec::new(), here: Vec::new(), sizes: Vec::new(), depth: 0, looped: plan.looped };
        pull.begin();
        pull.sites(scene, rt, r.slot, sites);
        let mut size = if plan.looped { [0.0; 2] } else { pull.size() };
        let Pull { mut missing, mut sizes, here, looped, .. } = pull;
        if looped {
            missing.clear();
            (size, sizes) = whole_way(p, plan, slot, &scratch, sites, props, facts, texts, letters, now, &mut missing);
        } else if check && missing.is_empty() {
            let (old, _) = whole_way(p, plan, slot, &scratch, sites, props, facts, texts, letters, now, &mut missing);
            if missing.is_empty() && old != size {
                eprintln!("rows   · CHECK slot {}: {size:?} measured, {old:?} the whole way", r.slot);
            }
        }
        for &(a, b) in slot.row_texts.iter().rev() { texts.swap(a as usize, b as usize); }
        let pending = !missing.is_empty();
        if pending { scratch.waits.insert(r.slot, (r.key, missing)); } else { scratch.waits.remove(&r.slot); }
        if looped { rt.plans.get_mut(&slot.proto).unwrap().looped = true; }
        rt.total_measures += 1;
        if ahead {
            rt.slots[r.slot].asked = Some(r.key);
            out.left = true;
            shaping += usize::from(pending);
            if !rt.slots[r.slot].sized { guessed.push(r.slot); }
            continue;
        }
        if pending {
            if now { out.waiting = true; } else { out.left = true; shaping += 1; }
            if !rt.slots[r.slot].sized { guessed.push(r.slot); }
            // (What it fills of the first screen is not known yet: a line or two, at the least.)
            if let Some(f) = r.list.and_then(|l| fill.get_mut(&l)) { *f -= size[1].max(40.0); }
            continue;
        }
        if let Some(f) = r.list.and_then(|l| fill.get_mut(&l)) {
            *f -= size[1].max(0.0);
        }
        let m = mean.entry(slot.proto).or_default();
        *m = (m.0 + 1.0, size[0], m.2 + size[1]);
        if set_size(slot, size, props, readers) {
            out.resized = true;
            out.rest_resized |= !now;
        }
        let st = &mut rt.slots[r.slot];
        st.text_sizes = sizes;
        scratch.words.insert(r.slot, (false, here));
        st.sized = true;
        st.measured = Some(r.key);
    }
    rt.scratch = scratch;
    if out.waiting {
        return out;
    }
    rt.placed_lists.extend(fill.into_keys());
    for i in guessed {
        let slot = &scene.lazy.slots[i];
        let Some(&(n, w, h)) = mean.get(&slot.proto) else { continue };
        out.resized |= set_size(slot, [w, (h / n).round()], props, readers);
        rt.slots[i].sized = true;
    }
    out
}

/// The rows the wheel is coming to were measured long ago, and their texts may have been let go
/// since: asked for again while they are still a few screens away, so nobody waits for them.
pub(super) fn ask_ahead(scene: &Scene, rt: &mut LazyRuntime, props: &Props, facts: &Facts, letters: &mut crate::text::Texts) {
    let c = Ctx { props, facts, seen: None };
    for (&i, (asked, keys)) in &mut rt.scratch.words {
        let slot = &scene.lazy.slots[i];
        let (Some(at), Some(scroll), Some(seen)) = (&slot.row_at, slot.row_scroll, &slot.row_seen) else { continue };
        let near = rt.slots[i].block.is_none() && slot.present.as_ref().is_none_or(|e| e.is_true(c))
            && (at.eval(c) - props[scroll.0 as usize].x).abs() < AHEAD_SCREENS * seen.eval(c);
        if near && !*asked {
            for key in keys.iter() { letters.ask_ahead(key); }
        }
        *asked = near;
    }
}

/// What the sizes of the rows read (`Plan::key`), and whether each is there: see `LazyRuntime::rows_read`.
fn rows_read(scene: &Scene, plans: &mut std::collections::HashMap<u32, Plan>) -> (Vec<u64>, Vec<u64>) {
    let mut bits = (Vec::new(), Vec::new());
    let mut set = |facts: bool, i: usize| {
        let b: &mut Vec<u64> = if facts { &mut bits.1 } else { &mut bits.0 };
        if b.len() <= i >> 6 {
            b.resize((i >> 6) + 1, 0);
        }
        b[i >> 6] |= 1 << (i & 63);
    };
    for slot in scene.lazy.slots.iter().filter(|s| s.row) {
        let plan = plans.entry(slot.proto).or_insert_with(|| { let (p, sites) = measured_proto(scene, slot.proto); Plan::new(p, sites) });
        let mut there = IdCollector::default();
        there.opt(&slot.present);
        for i in plan.props.iter().map(|&i| mapped(&slot.row_props, i)).chain(there.props.iter().map(|&i| i as usize)) {
            set(false, i);
        }
        for i in plan.facts.iter().map(|&i| mapped(&slot.row_facts, i)).chain(there.facts.iter().map(|&i| i as usize)) {
            set(true, i);
        }
    }
    bits
}

/// A prototype's number, as this row has it.
fn mapped(ids: &[(u32, u32)], i: u32) -> usize {
    ids.binary_search_by_key(&i, |a| a.0).map_or(i, |k| ids[k].1) as usize
}

fn set_size(slot: &LazySlot, size: [f32; 2], props: &mut Props, readers: &mut Readers) -> bool {
    let mut changed = false;
    for (id, v) in [slot.size_w, slot.size_h].into_iter().zip(size) {
        if props[id.0 as usize].x != v {
            props.set(id.0 as usize, v);
            readers.touch(id);
            changed = true;
        }
    }
    changed
}

/// The height of a piece no instance of which was ever seen and whose `size:` depends on what it
/// holds. Taken as nothing, a first screen of them would stamp rows that are far below it.
const UNKNOWN_PIECE: f32 = 160.0;

/// The size of a piece inside a row that is not stamped: what it had the last time this row was,
/// or else the last one any instance of that piece had, or what its own `size:` gives.
fn site_size(scene: &Scene, rt: &LazyRuntime, row: usize, site: &LazySlot, ordinal: u32, at: &mut Pull) -> [f32; 2] {
    let c = Ctx { props: &at.at.props, facts: &at.at.facts, seen: None };
    let choices = scene.lazy.choices(site);
    let choice = if choices.is_empty() { None } else { picked_choice(site, choices, c, at.texts) };
    if !site.when.is_true(c) || (choice.is_none() && !choices.is_empty()) {
        return [0.0; 2];
    }
    let (proto, row_props, row_facts) = match choice.and_then(|k| choices.get(k)) {
        Some(ch) => (ch.proto, &ch.row_props[..], &ch.row_facts[..]),
        None => (site.proto, &site.row_props[..], &site.row_facts[..]),
    };
    rt.slots[row].site_sizes.iter().find(|s| (s.0, s.1) == (ordinal, proto)).map(|s| s.2)
        .or_else(|| rt.last_sizes.get(&proto).copied())
        .or_else(|| scene.lazy.protos.get(proto as usize).and_then(|p| proto_size_hint(p.whole.as_deref().unwrap_or(p), proto, row_props, row_facts, at)).filter(|s| s[1] >= 0.5))
        .unwrap_or([0.0, UNKNOWN_PIECE])
}
