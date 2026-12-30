//! What a prototype does not show is not made (`docs/design-deferred-include.md` §14.9).
//!
//! A prototype compiled whole is cut where it hides: a group drawn under an opacity that is nothing
//! while a condition does not hold is taken out of it, with what only it uses, as a prototype of its
//! own (`Part`). An instance is stamped without its parts; each comes in when its condition holds
//! (`LazyRuntime::ask_parts`), between the two instructions that open and close its group, which
//! stay. So the drawing's order, the layout and the pixels are those of the whole.
//!
//! - Nothing is written again: a part's instructions, rules and expressions name things with the
//!   numbers of the whole, and `Own` says which of them are its own. The rest it finds in the one
//!   it was cut from (`Part::up_props`).
//! - What acts by itself (a spring's `follow`, a keyed list's places, a spin, an `on change`, an
//!   `every`) stays outside: it goes on while the group is hidden, as it always did.
//! - A sum worked out from what is inside and read outside only multiplied by the condition —the
//!   height of a card, by its presence— is written by the part, in a property that stays outside:
//!   while the part is away it is multiplied by nothing.
use super::*;
use std::rc::Rc;

/// `PLEAMAR_LAZY_PARTS=0`: prototypes are stamped whole, as before.
pub fn enabled() -> bool {
    static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| !std::env::var("PLEAMAR_LAZY_PARTS").is_ok_and(|v| matches!(v.trim(), "0" | "off" | "no")));
    #[cfg(test)]
    if OFF.with(std::cell::Cell::get) {
        return false;
    }
    *ON
}

#[cfg(test)]
thread_local! {
    pub static OFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A group of fewer instructions stays with what holds it: its place among the parts costs as much
/// (a slot, a block, a splice).
const FLOOR: usize = 10;

/// A group taken out of a prototype.
#[derive(Clone, Debug)]
pub struct Part {
    pub proto: Arc<LazyProto>,
    /// Not 0 while there is something of it to see, in the whole's numbers.
    pub when: Expr,
    /// Where it goes among the instructions of the one it was cut from (before that place).
    pub at_instr: usize,
    /// The list that scrolls and the `z:` block around it, in the whole's numbers, when they are the
    /// prototype's own.
    pub within: Option<ZoneId>,
    pub zblock: Option<u32>,
    /// What it and its own parts name that is not theirs: of the one it was cut from, or the row's.
    pub up_props: Vec<u32>,
    pub up_facts: Vec<u32>,
    pub up_texts: Vec<u32>,
    pub up_images: Vec<u32>,
}

/// Where the lists of a cut prototype come from: the places in the whole's, in order.
#[derive(Clone, Debug, Default)]
pub struct Own {
    pub props: Vec<u32>,
    pub facts: Vec<u32>,
    pub zones: Vec<u32>,
    pub zblocks: Vec<u32>,
    /// These are run in the whole's order, whatever part each is in (`LazyRuntime::splice`).
    pub behaviors: Vec<u32>,
    pub rules: Vec<u32>,
    /// Stretches of instructions: where each starts in the whole, and here.
    pub instrs: Vec<(u32, u32)>,
}

impl Own {
    pub fn instr(&self, k: usize) -> usize {
        let i = self.instrs.partition_point(|s| s.0 as usize <= k).max(1) - 1;
        let (from, to) = self.instrs[i];
        k - from as usize + to as usize
    }
    pub fn prop(&self, k: usize) -> Option<usize> {
        self.props.binary_search(&(k as u32)).ok()
    }
    pub fn fact(&self, k: usize) -> Option<usize> {
        self.facts.binary_search(&(k as u32)).ok()
    }
    pub fn zone(&self, z: u32) -> Option<u32> {
        self.zones.binary_search(&z).ok().map(|k| k as u32)
    }
    pub fn zblock(&self, z: u32) -> Option<u32> {
        self.zblocks.binary_search(&z).ok().map(|k| k as u32)
    }
}

/// Every prototype of `scene` that hides something, cut. Once, when the scene has been read (what
/// is kept on the disk is the whole).
pub fn cut_scene(scene: &mut Scene) {
    let l = &mut scene.lazy;
    if l.cut || !enabled() {
        return;
    }
    l.cut = true;
    for k in 0..l.protos.len() {
        let sites = l.nested.get(&(k as u32)).cloned().unwrap_or_default();
        // What a site inside the row reads or writes of it stays in the row.
        let mut held = IdCollector::default();
        for s in &sites {
            held.props.extend([s.size_w.0, s.size_h.0]);
            held.expr(&s.when);
            held.opt(&s.selector);
            held.opt(&s.visible);
            for t in &s.under {
                held.transform(t);
            }
            for c in l.choices(s) {
                held.props.extend(c.row_props.iter().map(|p| p.1));
                held.facts.extend(c.row_facts.iter().map(|p| p.1));
            }
            held.props.extend(s.row_props.iter().map(|p| p.1));
            held.facts.extend(s.row_facts.iter().map(|p| p.1));
            let inner = l.choices(s).iter().map(|c| c.proto).chain([s.proto]);
            for p in inner.filter_map(|p| l.protos.get(p as usize)) {
                held.props.extend(p.ext_props.iter().map(|p| p.0.0));
                held.facts.extend(p.ext_facts.iter().map(|f| f.0.0));
            }
            let deferred = l.choices(s).iter().filter_map(|c| c.deferred).chain(s.deferred);
            for b in deferred.filter_map(|d| l.deferred_bindings.get(d.bindings as usize)) {
                held.props.extend(b.params.iter().map(|p| p.1.0));
                held.facts.extend(b.facts.iter().map(|f| f.1.0));
            }
        }
        let Some((root, moved)) = cut(&l.protos[k], &held, &sites) else { continue };
        if !sites.is_empty() {
            l.nested.insert(k as u32, moved);
        }
        l.protos[k] = root;
    }
    for k in 0..l.protos.len() {
        let parts: Vec<_> = l.protos[k].parts.iter().map(|p| p.proto.clone()).collect();
        for p in parts {
            l.push_proto(p);
        }
    }
}

/// A unit's prototype, cut; the same when it hides nothing worth it.
pub fn cut_unit(whole: &Arc<LazyProto>) -> Arc<LazyProto> {
    if !enabled() || whole.own.is_some() {
        return whole.clone();
    }
    cut(whole, &IdCollector::default(), &[]).map_or_else(|| whole.clone(), |c| c.0)
}

impl LazyBranches {
    /// A prototype added to the scene, and those cut from it.
    pub fn push_proto(&mut self, proto: Arc<LazyProto>) -> u32 {
        let k = self.protos.len() as u32;
        self.part_ids.insert(Arc::as_ptr(&proto) as usize, k);
        self.protos.push(proto.clone());
        for p in &proto.parts {
            self.push_proto(p.proto.clone());
        }
        k
    }

    /// A prototype as it was compiled, before anything was cut from it: what a row is measured with.
    pub fn whole(&self, proto: u32) -> &LazyProto {
        let p = &self.protos[proto as usize];
        p.whole.as_deref().unwrap_or(p)
    }
}

/// An expression's children, each by `f`; a leaf, as it is.
fn mapped(e: &Expr, f: &mut impl FnMut(&Expr) -> Expr) -> Expr {
    use Expr::*;
    let mut k = |x: &Kid| Kid::new(f(&x.get()));
    match e {
        K(_) | P(_) | H(_) | Vel(_) | Target(_) | Letter(_) | Payload => e.clone(),
        Add(a, b) => Add(k(a), k(b)),
        Sub(a, b) => Sub(k(a), k(b)),
        Mul(a, b) => Mul(k(a), k(b)),
        Div(a, b) => Div(k(a), k(b)),
        Min(a, b) => Min(k(a), k(b)),
        Max(a, b) => Max(k(a), k(b)),
        Abs(a) => Abs(k(a)),
        Floor(a) => Floor(k(a)),
        Sin(a) => Sin(k(a)),
        Cos(a) => Cos(k(a)),
        Ceil(a) => Ceil(k(a)),
        Smoothstep(x, y, a) => Smoothstep(*x, *y, k(a)),
        Mix(a, b, t) => Mix(k(a), k(b), k(t)),
        Gt(a, b) => Gt(k(a), k(b)),
        And(a, b) => And(k(a), k(b)),
        Or(a, b) => Or(k(a), k(b)),
        Not(a) => Not(k(a)),
        Un(u, a) => Un(*u, k(a)),
        Bin(u, a, b) => Bin(*u, k(a), k(b)),
        Pick(i, o) => Pick(k(i), o.iter().map(f).collect()),
    }
}

/// A group that may be cut, or the prototype itself (the first).
struct Node {
    /// Its opening and closing instructions (for the prototype, around all of them).
    open: usize,
    close: usize,
    parent: usize,
    depth: usize,
    /// It is hidden when one of these is 0 (`Reader::classes`).
    classes: Vec<u32>,
    when: Expr,
}

/// Who reads or writes something: what is drawn, pressed or ruled in a node, or a behavior (which
/// goes where what it writes is read).
#[derive(Clone, Copy)]
enum By {
    Node(usize),
    Behavior(usize),
}

/// Reads a prototype's expressions: what each names, and what it does not matter while.
struct Reader<'a> {
    p: &'a LazyProto,
    /// The one behavior that writes a property and what it is (`Bind` or `Follow`), when nothing else does.
    writer: Vec<Option<usize>>,
    /// Each condition some group hides by, as a number: by the expression's words (`Expr::identity`).
    classes: HashMap<Vec<u64>, u32>,
    /// Those that, being 0, say that an expression is.
    said: HashMap<Vec<u64>, Vec<u32>>,
    n_classes: u32,
    zeros: HashMap<usize, Rc<Vec<u32>>>,
    /// Sets of classes seen over a read, once each.
    guards: Vec<Rc<Vec<u32>>>,
    guard_at: HashMap<Vec<u32>, usize>,
}

fn words(e: &Expr) -> Option<Vec<u64>> {
    let mut w = Vec::new();
    e.identity(&mut w).then_some(w)
}

fn union(a: &[u32], b: &[u32]) -> Vec<u32> {
    let mut v: Vec<u32> = a.iter().chain(b).copied().collect();
    v.sort_unstable();
    v.dedup();
    v
}

fn holds_all(all: &[u32], some: &[u32]) -> bool {
    some.iter().all(|x| all.binary_search(x).is_ok())
}

impl<'a> Reader<'a> {
    fn local(&self, p: PropId) -> Option<usize> {
        (p.0 as usize).checked_sub(self.p.src_props).filter(|k| *k < self.p.props.len())
    }

    /// What `p` is bound to, or follows.
    fn made(&self, p: PropId) -> Option<(&'a Expr, bool)> {
        match &self.p.behaviors[self.writer[self.local(p)?]?] {
            Behavior::Bind { to, .. } => Some((to, true)),
            Behavior::Follow { to, .. } => Some((to, false)),
            _ => None,
        }
    }

    /// `e` read through what is bound: as it is now, whenever it is asked, and not as it was when
    /// the binds last ran. `None`, too long to ask each round.
    fn now(&self, e: &Expr) -> Option<Expr> {
        fn go(r: &Reader, e: &Expr, left: &mut usize) -> Expr {
            if *left == 0 {
                return e.clone();
            }
            *left -= 1;
            if let Expr::P(p) = e && let Some((to, true)) = r.made(*p) {
                return go(r, to, left);
            }
            mapped(e, &mut |x| go(r, x, left))
        }
        let mut left = 200;
        let e = go(self, e, &mut left);
        (left > 0).then_some(e)
    }

    /// The classes of an opacity: it is nothing exactly when one of them is. False when it cannot be said.
    fn classes_of(&mut self, e: &Expr, out: &mut Vec<u32>, when: &mut Option<Expr>, deep: usize) -> bool {
        use Expr::*;
        if deep > 24 {
            return false;
        }
        match e {
            K(v) => *v != 0.0,
            Mul(a, b) => self.classes_of(&a.get(), out, when, deep + 1) && self.classes_of(&b.get(), out, when, deep + 1),
            // A `clamp` from 0.
            Min(a, b) if b.constant().is_some_and(|v| v > 0.0) => self.classes_of(&a.get(), out, when, deep + 1),
            Max(a, b) if b.constant() == Some(0.0) => self.classes_of(&a.get(), out, when, deep + 1),
            P(p) if self.made(*p).is_some_and(|m| m.1) => {
                let to = self.made(*p).unwrap().0;
                self.classes_of(to, out, when, deep + 1)
            }
            Letter(_) | Payload | Vel(_) | Target(_) => false,
            _ => {
                let Some(w) = words(e) else { return false };
                let Some(mut is) = self.now(e) else { return false };
                // On its way in or out, it is there while either says so.
                let towards = if let P(p) = e { self.made(*p).map(|m| m.0) } else { None };
                let mut names = vec![w];
                if let Some(to) = towards {
                    let (Some(w), Some(to)) = (words(to), self.now(to)) else { return false };
                    names.push(w);
                    is = Max(Abs(is.into()).into(), Abs(to.into()).into());
                }
                let class = match self.classes.get(&names[0]) {
                    Some(c) => *c,
                    None => {
                        self.n_classes += 1;
                        let class = self.n_classes;
                        self.classes.insert(names[0].clone(), class);
                        for n in names {
                            self.said.entry(n).or_default().push(class);
                        }
                        class
                    }
                };
                if !out.contains(&class) {
                    out.push(class);
                    *when = Some(match when.take() {
                        Some(w) => Mul(w.into(), is.into()),
                        None => is,
                    });
                }
                true
            }
        }
    }

    /// The classes any of which, being 0, makes `e` exactly 0.
    fn zero(&mut self, e: &Expr, deep: usize) -> Vec<u32> {
        use Expr::*;
        let mut out = words(e).and_then(|w| self.said.get(&w).cloned()).unwrap_or_default();
        if deep > 64 {
            return out;
        }
        let inside = match e {
            Mul(a, b) | And(a, b) => union(&self.zero_kid(a, deep), &self.zero_kid(b, deep)),
            Gt(a, b) if b.constant().is_some_and(|v| v >= 0.0) => self.zero_kid(a, deep).to_vec(),
            Min(a, b) if b.constant().is_some_and(|v| v >= 0.0) => self.zero_kid(a, deep).to_vec(),
            Max(a, b) if b.constant().is_some_and(|v| v <= 0.0) => self.zero_kid(a, deep).to_vec(),
            Abs(a) => self.zero_kid(a, deep).to_vec(),
            P(p) => match self.made(*p) {
                Some((to, true)) => self.zero(to, deep + 1),
                _ => Vec::new(),
            },
            _ => Vec::new(),
        };
        if !inside.is_empty() {
            out = union(&out, &inside);
        }
        out
    }

    fn zero_kid(&mut self, k: &Kid, deep: usize) -> Rc<Vec<u32>> {
        match k.get() {
            KidRef::Leaf(e) => Rc::new(self.zero(&e, deep + 1)),
            KidRef::Tree(e) => {
                let at = e as *const Expr as usize;
                if let Some(z) = self.zeros.get(&at) {
                    return z.clone();
                }
                let z = Rc::new(self.zero(e, deep + 1));
                self.zeros.insert(at, z.clone());
                z
            }
        }
    }

    fn guard(&mut self, g: Vec<u32>) -> usize {
        if let Some(k) = self.guard_at.get(&g) {
            return *k;
        }
        self.guards.push(Rc::new(g.clone()));
        self.guard_at.insert(g, self.guards.len() - 1);
        self.guards.len() - 1
    }

    /// What `e` names, each with the classes that make it not matter (`guards`).
    fn reads(&mut self, e: &Expr, guard: usize, seen: &mut HashSet<(usize, usize)>, out: &mut Vec<(bool, u32, usize)>) {
        use Expr::*;
        let mut kid = |r: &mut Self, k: &Kid, g: usize| match k.get() {
            KidRef::Leaf(e) => r.reads(&e, g, seen, out),
            KidRef::Tree(e) => {
                if seen.insert((e as *const Expr as usize, g)) {
                    r.reads(e, g, seen, out);
                }
            }
        };
        match e {
            K(_) | Letter(_) | Payload => {}
            P(p) | Vel(p) | Target(p) => out.push((false, p.0, guard)),
            H(h) => out.push((true, h.0, guard)),
            Mul(a, b) | And(a, b) => {
                let (za, zb) = (self.zero_kid(a, 0), self.zero_kid(b, 0));
                let under = |r: &mut Self, z: &[u32]| if z.is_empty() { guard } else { let g = union(&r.guards[guard], z); r.guard(g) };
                let (ga, gb) = (under(self, &zb), under(self, &za));
                kid(self, a, ga);
                kid(self, b, gb);
            }
            // (`if(c, x, y)`: with `c` at 0 the other side is not read.)
            Mix(a, b, t) => {
                let z = self.zero_kid(t, 0);
                let gb = if z.is_empty() { guard } else { let g = union(&self.guards[guard], &z); self.guard(g) };
                kid(self, a, guard);
                kid(self, b, gb);
                kid(self, t, guard);
            }
            Add(a, b) | Sub(a, b) | Div(a, b) | Min(a, b) | Max(a, b) | Gt(a, b) | Or(a, b) | Bin(_, a, b) => {
                kid(self, a, guard);
                kid(self, b, guard);
            }
            Abs(a) | Floor(a) | Sin(a) | Cos(a) | Ceil(a) | Not(a) | Un(_, a) | Smoothstep(_, _, a) => kid(self, a, guard),
            Pick(i, list) => {
                kid(self, i, guard);
                for e in list {
                    self.reads(e, guard, seen, out);
                }
            }
        }
    }
}

/// The zones a rule names, and whether the rule is only of them: one that fires by itself, or with a
/// zone nobody is in (`away`), goes on while they are hidden.
fn zones_of_rule(r: &Rule) -> (Vec<u32>, bool) {
    use Trigger::*;
    let (mut zones, of_zone) = match &r.when {
        Enter(z) | Leave(z) | Press(z) | Double(z) | Grab(z) | PressWith(z, _) | Release(z) | Wheel(z) | Pinch(z) | Drag(z) | Throw(z) | Receive(z) | Carry(z) => (vec![z.0], true),
        Hold { zone, .. } => (vec![zone.0], true),
        Above { zone, also, .. } => (std::iter::once(zone.0).chain(also.iter().map(|z| z.0)).collect(), true),
        Away { zone, also, .. } => (std::iter::once(zone.0).chain(also.iter().map(|z| z.0)).collect(), false),
        _ => (Vec::new(), false),
    };
    let of_zone = of_zone && zones.iter().all(|z| z & HOST_ID == 0);
    zones.extend(r.effects.iter().filter_map(|e| if let Effect::Ripple(z) = e { Some(z.0) } else { None }));
    zones.retain(|z| z & HOST_ID == 0);
    (zones, of_zone)
}

struct Tree(Vec<Node>);

impl Tree {
    fn above(&self, a: usize, mut b: usize) -> bool {
        while self.0[b].depth > self.0[a].depth {
            b = self.0[b].parent;
        }
        a == b
    }
    fn join(&self, mut a: usize, mut b: usize) -> usize {
        while a != b {
            if self.0[a].depth >= self.0[b].depth { a = self.0[a].parent } else { b = self.0[b].parent }
        }
        a
    }
    /// The deepest node at or over `low` where something read from `from` under `guards` may live: all
    /// the groups between are hidden only when the reading does not matter.
    fn reach(&self, low: usize, from: usize, guards: &[u32]) -> usize {
        let mut a = low;
        loop {
            if self.above(from, a) {
                let (mut k, mut all) = (a, true);
                while k != from {
                    all &= holds_all(guards, &self.0[k].classes);
                    k = self.0[k].parent;
                }
                if all {
                    return a;
                }
            } else if self.above(a, from) {
                return a;
            }
            a = self.0[a].parent;
        }
    }
}

/// `whole` without what it hides, and its sites with their places in what is left. `None`, it hides
/// nothing worth taking out. `held`: what its sites name of it.
fn cut(whole: &Arc<LazyProto>, held: &IdCollector, sites: &[LazySlot]) -> Option<(Arc<LazyProto>, Vec<LazySlot>)> {
    let started = std::time::Instant::now();
    let mut banned: HashSet<usize> = HashSet::new();
    // Each turn gives up at least one group: what cannot be taken out stays in what holds it.
    for _ in 0..200 {
        match attempt(whole, held, sites, &banned) {
            Ok(made) => {
                if let Some((root, _)) = &made
                    && crate::laps::kinds()
                {
                    let n = |f: fn(&LazyProto) -> usize| format!("{} of {}", f(root), f(whole));
                    println!(
                        "kinds · cut in {} parts ({} groups could not be) in {:.1} ms: instructions {} · properties {} · behaviors {} · zones {} · rules {} · facts {}",
                        root.with_parts().len() - 1, banned.len(), started.elapsed().as_secs_f64() * 1e3, n(|p| p.instrs.len()), n(|p| p.props.len()), n(|p| p.behaviors.len()), n(|p| p.zones.len()), n(|p| p.rules.len()), n(|p| p.facts.len())
                    );
                }
                return made;
            }
            Err(open) => banned.extend(open),
        }
    }
    None
}

type Cut = Option<(Arc<LazyProto>, Vec<LazySlot>)>;

/// `Err`: the groups opened there cannot be taken out.
fn attempt(whole: &Arc<LazyProto>, held: &IdCollector, sites: &[LazySlot], banned: &HashSet<usize>) -> Result<Cut, Vec<usize>> {
    let p: &LazyProto = whole;
    let (np, nf) = (p.props.len(), p.facts.len());
    let prop = |k: u32| (k as usize).checked_sub(p.src_props).filter(|k| *k < np);
    let fact = |k: u32| (k as usize).checked_sub(p.src_facts).filter(|k| *k < nf);

    // Who writes each property.
    let mut writer: Vec<Option<usize>> = vec![None; np];
    let mut written = vec![0u32; np];
    for (k, b) in p.behaviors.iter().enumerate() {
        let one = |q: &PropId, written: &mut Vec<u32>, writer: &mut Vec<Option<usize>>| {
            if let Some(q) = prop(q.0) {
                written[q] += 1;
                writer[q] = Some(k);
            }
        };
        match b {
            Behavior::Bind { prop, .. } | Behavior::Follow { prop, .. } | Behavior::Blink { prop, .. } | Behavior::Wave { prop, .. } | Behavior::Advance { prop, .. } => one(prop, &mut written, &mut writer),
            Behavior::Places { at, .. } => at.iter().for_each(|q| one(q, &mut written, &mut writer)),
            Behavior::Sort { ord, pos, .. } => ord.iter().chain(pos).for_each(|q| one(q, &mut written, &mut writer)),
            Behavior::Keep { scroll, .. } | Behavior::Stick { scroll, .. } => one(scroll, &mut written, &mut writer),
            Behavior::Gaze { x, y, .. } => [x, y].into_iter().for_each(|q| one(q, &mut written, &mut writer)),
        }
    }
    for r in &p.rules {
        for e in &r.effects {
            let q = match e {
                Effect::Animate(t) => t.prop,
                Effect::Impulse(q, _) | Effect::Fling { prop: q, .. } | Effect::Halt { prop: q, .. } => *q,
                _ => continue,
            };
            if let Some(q) = prop(q.0) {
                written[q] += 1;
            }
        }
    }
    for i in &p.instrs {
        if let Instr::Text { measure: Some((w, h)), .. } = i {
            for q in [w, h].into_iter().filter_map(|q| prop(q.0)) {
                written[q] += 1;
            }
        }
    }
    for q in p.springs.iter().filter_map(|s| prop(s.0.0)) {
        written[q] += 1;
    }
    for (w, n) in writer.iter_mut().zip(&written) {
        if *n != 1 {
            *w = None;
        }
    }
    let mut r = Reader { p, writer, classes: HashMap::new(), said: HashMap::new(), n_classes: 0, zeros: HashMap::new(), guards: vec![Rc::new(Vec::new())], guard_at: HashMap::from([(Vec::new(), 0)]) };

    // The groups that can hide, outermost first.
    let mut tree = Tree(vec![Node { open: 0, close: usize::MAX, parent: 0, depth: 0, classes: Vec::new(), when: Expr::K(1.0) }]);
    let mut within: Vec<usize> = Vec::new();
    let mut close_of = vec![usize::MAX; p.instrs.len()];
    let mut stays = vec![0u32; p.instrs.len() + 1];
    let mut open = Vec::new();
    for (k, i) in p.instrs.iter().enumerate() {
        stays[k + 1] = stays[k] + matches!(i, Instr::Particles(_) | Instr::Window { .. } | Instr::Terminal(_)) as u32;
        match i {
            Instr::Opacity(Some(_)) | Instr::Fade(_) | Instr::Effect(_) => open.push(k),
            Instr::Opacity(None) => if let Some(o) = open.pop() { close_of[o] = k },
            _ => {}
        }
    }
    for (k, i) in p.instrs.iter().enumerate() {
        let (Instr::Opacity(Some(e)) | Instr::Fade(e)) = i else { continue };
        let close = close_of[k];
        if close == usize::MAX || close - k - 1 < FLOOR || banned.contains(&k) || stays[close] != stays[k] || sites.iter().any(|s| s.at_instr > k && s.at_instr <= close) {
            continue;
        }
        let (mut classes, mut when) = (Vec::new(), None);
        if !r.classes_of(e, &mut classes, &mut when, 0) || classes.is_empty() {
            continue;
        }
        classes.sort_unstable();
        while tree.0[within.last().copied().unwrap_or(0)].close < k {
            within.pop();
        }
        let parent = within.last().copied().unwrap_or(0);
        // Seen whenever what holds it is: never out while it is in.
        let (mut up, mut over) = (parent, Vec::new());
        while up != 0 {
            over = union(&over, &tree.0[up].classes);
            up = tree.0[up].parent;
        }
        if holds_all(&over, &classes) {
            continue;
        }
        let depth = tree.0[parent].depth + 1;
        within.push(tree.0.len());
        tree.0.push(Node { open: k, close, parent, depth, classes, when: when.unwrap() });
    }
    if tree.0.len() == 1 {
        return Ok(None);
    }

    let instr_node: Vec<usize> = {
        let mut v = vec![0; p.instrs.len()];
        for (n, x) in tree.0.iter().enumerate().skip(1) {
            v[x.open + 1..x.close].fill(n);
        }
        v
    };
    let node_at = |k: usize| instr_node.get(k).copied().unwrap_or(0);

    // A zone goes with the group it is in if it is not there while that hides.
    let mut stay: Vec<usize> = Vec::new();
    let mut zone_node = Vec::with_capacity(p.zones.len());
    for z in &p.zones {
        let n = node_at(z.at);
        let zero = r.zero(&z.active, 0);
        let mut k = n;
        while k != 0 {
            if !holds_all(&zero, &tree.0[k].classes) {
                stay.push(tree.0[k].open);
            }
            k = tree.0[k].parent;
        }
        zone_node.push(n);
    }
    let mut zblock_node = Vec::with_capacity(p.zblocks.len());
    for z in &p.zblocks {
        let n = node_at(z.range.start);
        if n != 0 && (z.range.is_empty() || node_at(z.range.end - 1) != n) {
            stay.push(tree.0[n].open);
        }
        zblock_node.push(n);
    }
    // What its zones are in, when that is outside: one list, one block, the same for all of them.
    let mut within: Vec<Option<Option<u32>>> = vec![None; tree.0.len()];
    let mut zblock: Vec<Option<Option<u32>>> = vec![None; tree.0.len()];
    for (k, z) in p.zones.iter().enumerate() {
        for (of, node, into) in [(z.within.map(|w| w.0), &zone_node, &mut within), (z.zblock, &zblock_node, &mut zblock)] {
            let mut n = zone_node[k];
            while n != 0 && of.is_none_or(|w| node[w as usize] != n) {
                if into[n].is_some_and(|o| o != of) {
                    stay.push(tree.0[n].open);
                }
                into[n] = Some(of);
                n = tree.0[n].parent;
            }
        }
    }
    let mut rule_node = Vec::with_capacity(p.rules.len());
    for rule in &p.rules {
        let (zones, of_zone) = zones_of_rule(rule);
        let n = if of_zone { zone_node[zones[0] as usize] } else { 0 };
        if let Some(z) = zones.iter().map(|z| zone_node[*z as usize]).find(|z| *z != n) {
            stay.push(tree.0[z.max(n)].open);
        }
        rule_node.push(n);
    }

    if !stay.is_empty() {
        return Err(stay);
    }

    // Who names each property and fact.
    let mut prop_uses: Vec<Vec<(By, usize)>> = vec![Vec::new(); np];
    let mut fact_uses: Vec<Vec<By>> = vec![Vec::new(); nf];
    let mut uses = |ids: &IdCollector, n: usize| {
        for q in ids.props.iter().filter_map(|q| prop(*q)) {
            prop_uses[q].push((By::Node(n), 0));
        }
        for f in ids.facts.iter().filter_map(|f| fact(*f)) {
            fact_uses[f].push(By::Node(n));
        }
    };
    uses(held, 0);
    let mut node_ids: Vec<IdCollector> = (0..tree.0.len()).map(|_| IdCollector::default()).collect();
    for (k, i) in p.instrs.iter().enumerate() {
        node_ids[instr_node[k]].instr(i);
    }
    for (z, n) in p.zones.iter().zip(&zone_node) {
        node_ids[*n].zone(z);
    }
    for (z, n) in p.zblocks.iter().zip(&zblock_node) {
        node_ids[*n].expr(&z.z);
    }
    for (x, n) in p.rules.iter().zip(&rule_node) {
        node_ids[*n].rule(x);
    }
    for (z, h, q) in &p.zone_springs {
        node_ids[zone_node[z.0 as usize]].props.extend([h.0, q.0]);
    }
    node_ids[0].props.extend(p.springs.iter().map(|s| s.0.0).chain(p.prop_aliases.iter().map(|a| a.1.0)));
    for (n, ids) in node_ids.iter().enumerate() {
        uses(ids, n);
    }
    // A behavior goes where what it writes is read. One that acts by itself stays outside.
    let writes = |r: &Reader, k: usize| match &p.behaviors[k] {
        Behavior::Bind { prop: q, .. } => prop(q.0).filter(|q| r.writer[*q] == Some(k)),
        _ => None,
    };
    let goes: Vec<Option<usize>> = (0..p.behaviors.len()).map(|k| writes(&r, k)).collect();
    let mut behavior_reads: Vec<Vec<(bool, u32, usize)>> = Vec::with_capacity(p.behaviors.len());
    for (k, b) in p.behaviors.iter().enumerate() {
        let (mut out, mut seen) = (Vec::new(), HashSet::new());
        match b {
            Behavior::Bind { to, .. } | Behavior::Follow { to, .. } => r.reads(to, 0, &mut seen, &mut out),
            Behavior::Places { places, lengths, start, .. } => {
                for e in places.iter().chain(lengths.iter()).chain([&**start]) {
                    r.reads(e, 0, &mut seen, &mut out);
                }
            }
            _ => {}
        }
        // What it writes too, and all that those of other kinds name.
        let mut ids = IdCollector::default();
        match b {
            Behavior::Bind { prop, .. } | Behavior::Follow { prop, .. } => { ids.props.insert(prop.0); }
            Behavior::Places { at, .. } => ids.props.extend(at.iter().map(|q| q.0)),
            _ => ids.behavior(b),
        }
        // (A bind going where its property is read does not itself say where.)
        for q in ids.props.iter().filter_map(|q| prop(*q)).filter(|q| goes[k] != Some(*q)) {
            prop_uses[q].push((By::Node(0), 0));
        }
        for f in ids.facts.iter().filter_map(|f| fact(*f)) {
            fact_uses[f].push(By::Node(0));
        }
        for &(is_fact, id, g) in &out {
            if is_fact {
                if let Some(f) = fact(id) { fact_uses[f].push(By::Behavior(k)); }
            } else if let Some(q) = prop(id) {
                prop_uses[q].push((By::Behavior(k), g));
            }
        }
        behavior_reads.push(out);
    }

    // Where it looks like it belongs: where it is drawn with, or what it is made from is. What is read
    // only where it may not matter goes there.
    let mut looks: Vec<Option<usize>> = prop_uses.iter().map(|u| u.iter().filter_map(|(b, _)| if let By::Node(n) = b { Some(*n) } else { None }).reduce(|a, b| tree.join(a, b))).collect();
    for _ in 0..2 {
        for (k, to) in goes.iter().enumerate() {
            let Some(q) = *to else { continue };
            if looks[q].is_none() {
                looks[q] = behavior_reads[k].iter().filter(|x| !x.0).filter_map(|x| looks[prop(x.1)?]).reduce(|a, b| tree.join(a, b));
            }
        }
    }
    // `live`: where each property has to be right. What is read outside only multiplied by the
    // presence of a group is right while the group is there.
    let mut live: Vec<Option<usize>> = prop_uses.iter().zip(&looks).map(|(u, l)| if u.is_empty() { Some(l.unwrap_or(0)) } else { None }).collect();
    let guards = r.guards.clone();
    let node_of = |live: &[Option<usize>], k: usize| match goes[k] {
        Some(q) => live[q],
        None => Some(0),
    };
    loop {
        let mut moved = false;
        // (What reads something is mostly made after it: from the last one, few rounds.)
        for q in (0..np).rev() {
            let mut at = live[q];
            for guarded in [false, true] {
                for &(by, g) in &prop_uses[q] {
                    if (g != 0) != guarded {
                        continue;
                    }
                    let Some(from) = (match by { By::Node(n) => Some(n), By::Behavior(k) => node_of(&live, k) }) else { continue };
                    at = Some(match at {
                        None if !guarded => from,
                        None => tree.reach(looks[q].unwrap_or(from), from, &guards[g]),
                        Some(a) if !guarded => tree.join(a, from),
                        Some(a) => tree.reach(a, from, &guards[g]),
                    });
                }
            }
            if at != live[q] {
                live[q] = at;
                moved = true;
            }
        }
        if moved {
            continue;
        }
        // (Read only by each other: nobody's.)
        for l in live.iter_mut().filter(|l| l.is_none()) {
            *l = Some(0);
            moved = true;
        }
        if !moved {
            break;
        }
    }

    // Where each thing is kept: in what holds all those that name it.
    let who = |by: &By| match by { By::Node(n) => *n, By::Behavior(k) => node_of(&live, *k).unwrap() };
    let mut prop_node: Vec<usize> = prop_uses.iter().map(|u| u.iter().map(|(b, _)| who(b)).reduce(|a, b| tree.join(a, b)).unwrap_or(usize::MAX)).collect();
    for (k, q) in goes.iter().enumerate() {
        if let Some(q) = *q {
            let n = node_of(&live, k).unwrap();
            prop_node[q] = if prop_node[q] == usize::MAX { n } else { tree.join(prop_node[q], n) };
        }
    }
    let fact_node: Vec<usize> = fact_uses.iter().map(|u| u.iter().map(who).reduce(|a, b| tree.join(a, b)).unwrap_or(0)).collect();
    for n in &mut prop_node {
        if *n == usize::MAX { *n = 0; }
    }

    // Each node's own lists, and what it names of those over it.
    let behavior_node: Vec<usize> = (0..p.behaviors.len()).map(|k| node_of(&live, k).unwrap()).collect();
    for (b, n) in p.behaviors.iter().zip(&behavior_node) {
        node_ids[*n].behavior(b);
    }
    let counted = p.counter_names();
    let n_nodes = tree.0.len();
    let places = |of: &[usize], n: usize| -> Vec<u32> { of.iter().enumerate().filter(|(_, x)| **x == n).map(|(k, _)| k as u32).collect() };
    let froms: Vec<Own> = (0..n_nodes).map(|n| {
        let mut instrs: Vec<(u32, u32)> = Vec::new();
        let mut here = 0u32;
        for (k, x) in instr_node.iter().enumerate() {
            if *x == n {
                if k == 0 || instr_node[k - 1] != n { instrs.push((k as u32, here)); }
                here += 1;
            }
        }
        if instrs.is_empty() { instrs.push((0, 0)); }
        Own { props: places(&prop_node, n), facts: places(&fact_node, n), zones: places(&zone_node, n), zblocks: places(&zblock_node, n), behaviors: places(&behavior_node, n), rules: places(&rule_node, n), instrs }
    }).collect();
    let of = |list: &[u32], k: usize| list.partition_point(|x| (*x as usize) < k);
    let mut parts: Vec<Vec<Part>> = (0..n_nodes).map(|_| Vec::new()).collect();
    let mut root = None;
    // (A group is opened after the one that holds it: the last ones first.)
    for n in (0..n_nodes).rev() {
        let x = &tree.0[n];
        let from = &froms[n];
        let mut mine: Vec<Part> = std::mem::take(&mut parts[n]);
        mine.reverse();
        let named = |ids: &HashSet<u32>, ups: fn(&Part) -> &[u32], mine_too: &dyn Fn(u32) -> bool| -> Vec<u32> {
            let mut v: Vec<u32> = ids.iter().copied().chain(mine.iter().flat_map(|q| ups(q).iter().copied())).collect();
            v.retain(|k| k & HOST_ID == 0 && !mine_too(*k));
            v.sort_unstable();
            v.dedup();
            v
        };
        let up_props = named(&node_ids[n].props, |q| &q.up_props, &|k| (k as usize).checked_sub(p.src_props).is_some_and(|k| from.prop(k).is_some()));
        let up_facts = named(&node_ids[n].facts, |q| &q.up_facts, &|k| (k as usize).checked_sub(p.src_facts).is_some_and(|k| from.fact(k).is_some()));
        let up_texts = named(&node_ids[n].texts, |q| &q.up_texts, &|_| false);
        let up_images = named(&node_ids[n].images, |q| &q.up_images, &|_| false);
        let proto = LazyProto {
            row_var: p.row_var.clone(),
            row_model: p.row_model.clone(),
            row_k: p.row_k,
            row_keyed: p.row_keyed,
            row_count: p.row_count,
            src_props: p.src_props,
            src_instrs: p.src_instrs,
            src_behaviors: p.src_behaviors,
            src_zblocks: p.src_zblocks,
            src_facts: p.src_facts,
            src_zparent: p.src_zparent,
            src_copies: p.src_copies,
            // (A part has its names and its `z:` numbers from the one it is in.)
            copies_span: if n == 0 { p.copies_span } else { 0 },
            zparent_span: if n == 0 { p.zparent_span } else { 0 },
            instrs: p.instrs.iter().zip(&instr_node).filter(|(_, x)| **x == n).map(|(i, _)| i.clone()).collect(),
            props: from.props.iter().map(|k| p.props[*k as usize]).collect(),
            behaviors: from.behaviors.iter().map(|k| p.behaviors[*k as usize].clone()).collect(),
            zones: from.zones.iter().map(|k| p.zones[*k as usize].clone()).collect(),
            rules: from.rules.iter().map(|k| p.rules[*k as usize].clone()).collect(),
            zblocks: from.zblocks.iter().map(|k| p.zblocks[*k as usize].clone()).collect(),
            zone_springs: p.zone_springs.iter().filter(|s| zone_node[s.0.0 as usize] == n).copied().collect(),
            facts: from.facts.iter().map(|k| p.facts[*k as usize]).collect(),
            prop_aliases: if n == 0 { p.prop_aliases.clone() } else { Vec::new() },
            counters: if n == 0 { p.counters.clone() } else { Vec::new() },
            springs: if n == 0 { p.springs.clone() } else { Vec::new() },
            ext_facts: if n == 0 { p.ext_facts.clone() } else { Vec::new() },
            ext_texts: if n == 0 { p.ext_texts.clone() } else { Vec::new() },
            ext_props: if n == 0 { p.ext_props.clone() } else { Vec::new() },
            ext_images: if n == 0 { p.ext_images.clone() } else { Vec::new() },
            whole: (n == 0).then(|| whole.clone()),
            parts: mine,
            own: Some(Box::new(from.clone())),
            counter_names: std::sync::OnceLock::from(counted.clone()),
        };
        if n == 0 {
            root = Some(Arc::new(proto));
            break;
        }
        let up = &froms[x.parent];
        let part = Part {
            proto: Arc::new(proto),
            when: x.when.clone(),
            at_instr: up.instr(x.close),
            within: within[n].flatten().map(ZoneId),
            zblock: zblock[n].flatten(),
            up_props,
            up_facts,
            up_texts,
            up_images,
        };
        parts[x.parent].push(part);
    }
    let Some(root) = root else { return Ok(None) };
    let sites = sites.iter().cloned().map(|mut s| {
        s.at_instr = froms[0].instr(s.at_instr);
        s.at_behavior = of(&froms[0].behaviors, s.at_behavior);
        s.at_rule = of(&froms[0].rules, s.at_rule);
        s
    }).collect();
    Ok(Some((root, sites)))
}

impl LazyProto {
    /// The prototype and all that was cut from it.
    pub fn with_parts(&self) -> Vec<&LazyProto> {
        let mut all = vec![self];
        let mut k = 0;
        while k < all.len() {
            let p = all[k];
            all.extend(p.parts.iter().map(|q| &*q.proto));
            k += 1;
        }
        all
    }
}
