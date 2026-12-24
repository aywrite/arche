//! Prototype extension counter.
pub const PLIES: usize = 260;
#[derive(Clone, Debug)]
pub struct Iteration {
    pub root_depth: u8,
    pub nodes: u64,
    pub most_singular: u16,
    pub most_check: u16,
    pub most_both: u16,
    pub deepest: u8, // full width
    pub deepest_any: u8,
    pub most_remaining: u8,
    pub by_singular: Vec<u64>,
    pub by_both: Vec<u64>,
    pub by_ply: Vec<u64>, // nodes whose full width ancestor is at ply
    pub grants_by_ply: Vec<u64>,
    pub checks: u64,
}
impl Iteration {
    pub fn new(root_depth: u8) -> Self {
        Self {
            root_depth,
            nodes: 0,
            most_singular: 0,
            most_check: 0,
            most_both: 0,
            deepest: 0,
            deepest_any: 0,
            most_remaining: 0,
            by_singular: vec![0; PLIES],
            by_both: vec![0; 2 * PLIES],
            by_ply: vec![0; PLIES],
            grants_by_ply: vec![0; PLIES],
            checks: 0,
        }
    }
}
#[derive(Debug)]
pub struct Tally {
    pub singular: Vec<u16>,
    check: Vec<u16>,
    lifted: Vec<u16>,
    at: (usize, usize, usize),
    pub iterations: Vec<Iteration>,
}
impl Default for Tally {
    fn default() -> Self {
        Self {
            singular: vec![0; PLIES],
            check: vec![0; PLIES],
            lifted: vec![0; PLIES],
            at: (0, 0, 0),
            iterations: vec![],
        }
    }
}
impl Tally {
    fn it(&mut self) -> &mut Iteration {
        self.iterations.last_mut().unwrap()
    }
    pub fn root(&mut self, depth: u8, check: bool) {
        if self.iterations.last().is_none_or(|i| i.root_depth != depth) {
            self.iterations.push(Iteration::new(depth));
        }
        self.lifted[0] = 0;
        self.singular[0] = 0;
        self.check[0] = u16::from(check);
        self.at = (0, usize::from(check), 0);
        self.node(0);
    }
    /// A full width node or leaf entered at ply, extended by check or not.
    pub fn enter(&mut self, ply: usize, check: bool, remaining: u8) {
        let s = self.singular[ply - 1] + self.lifted[ply - 1];
        let c = self.check[ply - 1] + u16::from(check);
        self.singular[ply] = s;
        self.check[ply] = c;
        self.lifted[ply] = 0;
        self.at = (s as usize, (s + c) as usize, ply);
        let it = self.it();
        it.most_singular = it.most_singular.max(s);
        it.most_check = it.most_check.max(c);
        it.most_both = it.most_both.max(s + c);
        it.deepest = it.deepest.max(ply as u8);
        it.most_remaining = it.most_remaining.max(remaining);
        it.checks += u64::from(check);
        self.node(ply);
    }
    pub fn node(&mut self, ply: usize) {
        let (s, b, p) = self.at;
        let it = self.it();
        it.deepest_any = it.deepest_any.max(ply as u8);
        it.nodes += 1;
        it.by_singular[s] += 1;
        it.by_both[b] += 1;
        it.by_ply[p] += 1;
    }
    pub fn lift(&mut self, ply: usize, by: u8) {
        self.lifted[ply] = u16::from(by);
        if by > 0 {
            self.it().grants_by_ply[ply] += 1;
        }
    }
    pub fn unlift(&mut self, ply: usize) {
        self.lifted[ply] = 0;
    }
}
