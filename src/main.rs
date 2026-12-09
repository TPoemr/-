use eframe::egui;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rodio::buffer::SamplesBuffer;
use rodio::{OutputStream, OutputStreamHandle, Sink};

/// 棋盘边长
const BOARD_SIZE: usize = 15;

/// 四个方向：水平、垂直、正斜、反斜
const DIRS: [(isize, isize); 4] = [(0, 1), (1, 0), (1, 1), (1, -1)];

/// 落子动画时长（毫秒）
const ANIM_MS: f32 = 180.0;

// ---------------------------------------------------------------------------
// 基础类型
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Cell {
    Empty,
    Black,
    White,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Player {
    Black,
    White,
}

impl Player {
    fn cell(&self) -> Cell {
        match self {
            Player::Black => Cell::Black,
            Player::White => Cell::White,
        }
    }
    fn opponent(&self) -> Player {
        match self {
            Player::Black => Player::White,
            Player::White => Player::Black,
        }
    }
    fn name(&self) -> &'static str {
        match self {
            Player::Black => "黑棋",
            Player::White => "白棋",
        }
    }
}

fn player_of(cell: Cell) -> Player {
    match cell {
        Cell::White => Player::White,
        _ => Player::Black,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum GameState {
    Playing,
    Won(Cell),
    Draw,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum GameMode {
    VsAi,
    TwoPlayer,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Difficulty {
    Easy,
    Medium,
    Hard,
}

impl Difficulty {
    fn label(&self) -> &'static str {
        match self {
            Difficulty::Easy => "简单",
            Difficulty::Medium => "普通",
            Difficulty::Hard => "困难",
        }
    }
}

// ---------------------------------------------------------------------------
// 棋盘
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Board {
    grid: [[Cell; BOARD_SIZE]; BOARD_SIZE],
    history: Vec<(usize, usize, Cell)>,
}

impl Board {
    fn new() -> Self {
        Board {
            grid: [[Cell::Empty; BOARD_SIZE]; BOARD_SIZE],
            history: Vec::new(),
        }
    }

    fn in_bounds(&self, row: usize, col: usize) -> bool {
        row < BOARD_SIZE && col < BOARD_SIZE
    }

    fn is_empty(&self, row: usize, col: usize) -> bool {
        self.in_bounds(row, col) && self.grid[row][col] == Cell::Empty
    }

    fn place(&mut self, row: usize, col: usize, cell: Cell) -> bool {
        if !self.is_empty(row, col) {
            return false;
        }
        self.grid[row][col] = cell;
        self.history.push((row, col, cell));
        true
    }

    fn undo(&mut self) -> Option<(usize, usize, Cell)> {
        if let Some((row, col, cell)) = self.history.pop() {
            self.grid[row][col] = Cell::Empty;
            Some((row, col, cell))
        } else {
            None
        }
    }

    fn last_pos(&self) -> Option<(usize, usize)> {
        self.history.last().map(|&(r, c, _)| (r, c))
    }

    fn is_full(&self) -> bool {
        self.grid
            .iter()
            .all(|row| row.iter().all(|&c| c != Cell::Empty))
    }

    /// 从 (row,col) 沿 (dr,dc) 方向统计连续等于 cell 的棋子数量（不含起点）
    fn count_side(&self, row: usize, col: usize, dr: isize, dc: isize, cell: Cell) -> usize {
        let mut n = 0;
        let mut r = row as isize + dr;
        let mut c = col as isize + dc;
        while r >= 0 && c >= 0 && (r as usize) < BOARD_SIZE && (c as usize) < BOARD_SIZE {
            if self.grid[r as usize][c as usize] == cell {
                n += 1;
                r += dr;
                c += dc;
            } else {
                break;
            }
        }
        n
    }

    /// 假设在 (row,col) 落下 cell 后，最长连续同色数
    fn max_run(&self, row: usize, col: usize, cell: Cell) -> usize {
        let mut best = 0;
        for (dr, dc) in DIRS {
            let count = 1
                + self.count_side(row, col, dr, dc, cell)
                + self.count_side(row, col, -dr, -dc, cell);
            if count > best {
                best = count;
            }
        }
        best
    }

    /// 若黑棋在此落子会触犯禁手，返回原因；成五则不判禁手（返回 None）。
    fn black_forbidden(&self, row: usize, col: usize) -> Option<&'static str> {
        let s = shape_after(self, row, col, Cell::Black);
        if s.overline {
            return Some("长连禁手");
        }
        if s.five {
            return None; // 正好成五，获胜
        }
        if s.fours >= 2 {
            return Some("四四禁手");
        }
        if s.fours == 0 && s.open_threes >= 2 {
            return Some("三三禁手");
        }
        None
    }
}

// ---------------------------------------------------------------------------
// 棋形模式库（Renju 完整匹配）
//
// 以候选点为中心抽取 11 格相对直线：1=己方, 2=对方/界外(墙), 0=空。
// 通过「五子窗口」匹配识别四/活四，通过「能否一步成活四」识别活三，
// 并以「己方占位集合去重」精确统计同线四的数量（直四只算一个四）。
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Default)]
struct DirShape {
    five: bool,
    overline: bool,
    /// 该方向形成的「四」的数量（直四/冲四/断四均记 1，同线两四记 2）
    fours: u32,
    /// 是否形成「活四」（两端皆空、不可阻挡）
    open_four: bool,
    /// 是否形成「活三」（可一步变活四）
    open_three: bool,
}

#[derive(Clone, Copy, Default)]
struct Shape {
    five: bool,
    overline: bool,
    open_four: bool,
    fours: u32,
    open_threes: u32,
}

fn extract_line(
    board: &Board,
    row: usize,
    col: usize,
    dr: isize,
    dc: isize,
    cell: Cell,
) -> [u8; 11] {
    let mut line = [2u8; 11];
    for k in -5isize..=5 {
        let i = (k + 5) as usize;
        if k == 0 {
            line[i] = 1;
            continue;
        }
        let r = row as isize + dr * k;
        let c = col as isize + dc * k;
        if r >= 0 && c >= 0 && (r as usize) < BOARD_SIZE && (c as usize) < BOARD_SIZE {
            let g = board.grid[r as usize][c as usize];
            line[i] = if g == cell {
                1
            } else if g == Cell::Empty {
                0
            } else {
                2
            };
        } else {
            line[i] = 2;
        }
    }
    line
}

fn run_through(line: &[u8; 11], idx: usize) -> usize {
    if line[idx] != 1 {
        return 0;
    }
    let mut n = 1;
    let mut i = idx as isize - 1;
    while i >= 0 && line[i as usize] == 1 {
        n += 1;
        i -= 1;
    }
    let mut j = idx + 1;
    while j < 11 && line[j] == 1 {
        n += 1;
        j += 1;
    }
    n
}

/// 经过 idx 的 4 连是否构成「活四」（两端皆空）
fn open_four_through(line: &[u8; 11], idx: usize) -> bool {
    if line[idx] != 1 {
        return false;
    }
    let mut l = idx;
    while l > 0 && line[l - 1] == 1 {
        l -= 1;
    }
    let mut r = idx;
    while r < 10 && line[r + 1] == 1 {
        r += 1;
    }
    if r - l + 1 != 4 {
        return false;
    }
    let left_open = l > 0 && line[l - 1] == 0;
    let right_open = r < 10 && line[r + 1] == 0;
    left_open && right_open
}

/// 单方向棋形分类（模式库匹配）
fn dir_shape(line: &[u8; 11]) -> DirShape {
    let mut d = DirShape::default();
    let run = run_through(line, 5);
    if run >= 5 {
        d.five = true;
        if run >= 6 {
            d.overline = true;
        }
        return d;
    }

    // 数「四」：扫描含中心(索引5)的 5 子窗口，恰为 4 己方 + 1 空、无对方者，
    // 以己方占位掩码去重（直四的两个窗口占位相同 → 只记 1）。
    let mut masks: Vec<u32> = Vec::new();
    for start in 1..=5usize {
        let mut own = 0u32;
        let mut opp = 0u32;
        let mut mask = 0u32;
        for k in 0..5 {
            let idx = start + k;
            match line[idx] {
                1 => {
                    own += 1;
                    mask |= 1u32 << idx;
                }
                2 => opp += 1,
                _ => {}
            }
        }
        if opp == 0 && own == 4 && !masks.contains(&mask) {
            masks.push(mask);
        }
    }
    d.fours = masks.len() as u32;

    // 活四：中心所在的 4 连两端皆空
    if open_four_through(line, 5) {
        d.open_four = true;
    }

    // 活三：仅当本方向不构成四时，判断能否一步做成活四
    if d.fours == 0 {
        for i in 0..11 {
            if line[i] == 0 {
                let mut t = *line;
                t[i] = 1;
                if open_four_through(&t, i) {
                    d.open_three = true;
                    break;
                }
            }
        }
    }

    d
}

/// 兼容旧接口：该直线是否为活三（仅测试使用）
#[allow(dead_code)]
fn is_open_three_line(line: &[u8; 11]) -> bool {
    dir_shape(line).open_three
}

/// 中心连续段两端的空点数（用于二维/一维评分的细节区分）
fn open_ends_through(line: &[u8; 11]) -> i32 {
    let mut l = 5usize;
    while l > 0 && line[l - 1] == 1 {
        l -= 1;
    }
    let mut r = 5usize;
    while r < 10 && line[r + 1] == 1 {
        r += 1;
    }
    let mut e = 0;
    if l > 0 && line[l - 1] == 0 {
        e += 1;
    }
    if r < 10 && line[r + 1] == 0 {
        e += 1;
    }
    e
}

/// 单方向评分（越大越有利），由棋形库驱动
fn dir_score(line: &[u8; 11]) -> i64 {
    let d = dir_shape(line);
    if d.five {
        return 1_000_000;
    }
    let mut s = d.fours as i64 * 20_000;
    if d.open_four {
        s += 180_000;
    }
    if d.open_three {
        s += 5_000;
    }
    if d.fours == 0 && !d.open_three {
        let run = run_through(line, 5) as i64;
        let ends = open_ends_through(line);
        s += match (run, ends) {
            (3, 1) => 600,
            (2, 2) => 300,
            (2, 1) => 60,
            (1, 2) => 20,
            (1, 1) => 3,
            _ => 0,
        };
    }
    s
}

fn attack_score(board: &Board, row: usize, col: usize, cell: Cell) -> i64 {
    let mut total = 0;
    for (dr, dc) in DIRS {
        total += dir_score(&extract_line(board, row, col, dr, dc, cell));
    }
    total
}

fn shape_after(board: &Board, row: usize, col: usize, cell: Cell) -> Shape {
    let mut s = Shape::default();
    for (dr, dc) in DIRS {
        let line = extract_line(board, row, col, dr, dc, cell);
        let d = dir_shape(&line);
        if d.overline {
            s.overline = true;
        }
        if d.five {
            s.five = true;
            continue;
        }
        s.fours += d.fours;
        if d.open_four {
            s.open_four = true;
        }
        if d.open_three {
            s.open_threes += 1;
        }
    }
    s
}

fn is_win_shape(s: &Shape, cell: Cell, renju: bool) -> bool {
    if !s.five {
        return false;
    }
    if cell == Cell::Black && renju && s.overline {
        return false;
    }
    true
}

fn would_win(board: &Board, row: usize, col: usize, cell: Cell, renju: bool) -> bool {
    let run = board.max_run(row, col, cell);
    if run < 5 {
        return false;
    }
    if cell == Cell::Black && renju && run >= 6 {
        return false;
    }
    true
}

fn forced_win_shape(s: &Shape) -> bool {
    s.open_four || s.fours >= 2 || (s.fours >= 1 && s.open_threes >= 1)
}

fn double_three_shape(s: &Shape) -> bool {
    s.open_threes >= 2 && s.fours == 0
}

// ---------------------------------------------------------------------------
// 强制胜利搜索（VCF）与搜索预算
// ---------------------------------------------------------------------------

struct Budget {
    nodes: u64,
    limit: u64,
    deadline: Instant,
}

impl Budget {
    fn new(ms: u64) -> Self {
        Budget {
            nodes: 0,
            limit: 1_500_000,
            deadline: Instant::now() + Duration::from_millis(ms),
        }
    }
    fn expired(&self) -> bool {
        self.nodes > self.limit || Instant::now() >= self.deadline
    }
}

fn has_neighbor_at(board: &Board, row: usize, col: usize, radius: isize) -> bool {
    for dr in -radius..=radius {
        for dc in -radius..=radius {
            if dr == 0 && dc == 0 {
                continue;
            }
            let r = row as isize + dr;
            let c = col as isize + dc;
            if r >= 0 && c >= 0 && (r as usize) < BOARD_SIZE && (c as usize) < BOARD_SIZE
                && board.grid[r as usize][c as usize] != Cell::Empty
            {
                return true;
            }
        }
    }
    false
}

fn gen_candidates(board: &Board) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    for r in 0..BOARD_SIZE {
        for c in 0..BOARD_SIZE {
            if board.grid[r][c] != Cell::Empty {
                continue;
            }
            if has_neighbor_at(board, r, c, 2) {
                out.push((r, c));
            }
        }
    }
    if out.is_empty() && board.grid[BOARD_SIZE / 2][BOARD_SIZE / 2] == Cell::Empty {
        out.push((BOARD_SIZE / 2, BOARD_SIZE / 2));
    }
    out
}

/// 某方是否已经存在「落子即五」的点（即对方已有四的威胁）
fn has_immediate_five(board: &Board, cell: Cell, renju: bool) -> bool {
    for (r, c) in gen_candidates(board) {
        let run = board.max_run(r, c, cell);
        if run >= 5 && !(cell == Cell::Black && renju && run >= 6) {
            return true;
        }
    }
    false
}

/// 在 (row,col) 附近找「若再落 side 即成五」的空点（即该四的成五点）
fn five_completions(board: &Board, side: Cell, row: usize, col: usize) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    for dr in -4i32..=4 {
        for dc in -4i32..=4 {
            let rr = row as i32 + dr;
            let cc = col as i32 + dc;
            if rr < 0 || cc < 0 || rr >= BOARD_SIZE as i32 || cc >= BOARD_SIZE as i32 {
                continue;
            }
            let (rr, cc) = (rr as usize, cc as usize);
            if board.grid[rr][cc] != Cell::Empty {
                continue;
            }
            if board.max_run(rr, cc, side) >= 5 {
                out.push((rr, cc));
            }
        }
    }
    out
}

/// VCF：通过连续冲四（活四或逼对手堵的冲四）寻找强制胜利
fn vcf_win(
    board: &mut Board,
    side: Cell,
    opp: Cell,
    depth: i32,
    renju: bool,
    budget: &mut Budget,
) -> Option<(usize, usize)> {
    if depth <= 0 || budget.expired() {
        return None;
    }
    budget.nodes += 1;

    let cands = gen_candidates(board);

    // 1) 直接成五
    for &(r, c) in &cands {
        let run = board.max_run(r, c, side);
        if run >= 5 && !(side == Cell::Black && renju && run >= 6) {
            return Some((r, c));
        }
    }
    if depth == 1 {
        return None;
    }

    // 2) 尝试所有能形成「四」的着法（按攻击价值排序）
    let mut fours: Vec<(i64, usize, usize)> = Vec::new();
    for &(r, c) in &cands {
        if side == Cell::Black && renju && board.black_forbidden(r, c).is_some() {
            continue;
        }
        let sh = shape_after(board, r, c, side);
        if sh.five {
            continue;
        }
        if sh.fours >= 1 {
            fours.push((attack_score(board, r, c, side), r, c));
        }
    }
    fours.sort_by(|a, b| b.0.cmp(&a.0));

    for (_s, r, c) in fours {
        if budget.expired() {
            return None;
        }
        board.grid[r][c] = side;

        // 若对手此刻能直接成五，则该冲四无效（对手先赢）
        if has_immediate_five(board, opp, renju) {
            board.grid[r][c] = Cell::Empty;
            continue;
        }

        let comps = five_completions(board, side, r, c);
        let mut win = false;
        if comps.len() >= 2 {
            // 活四：两个成五点，无法同时堵住
            win = true;
        } else if comps.len() == 1 {
            let (br, bc) = comps[0];
            // 对手被迫封堵
            board.grid[br][bc] = opp;
            let opp_run = board.max_run(br, bc, opp);
            let opp_won = opp_run >= 5 && !(opp == Cell::Black && renju && opp_run >= 6);
            if !opp_won && vcf_win(board, side, opp, depth - 1, renju, budget).is_some() {
                win = true;
            }
            board.grid[br][bc] = Cell::Empty;
        }

        board.grid[r][c] = Cell::Empty;
        if win {
            return Some((r, c));
        }
    }
    None
}

// ---------------------------------------------------------------------------
// AI
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// VCT（连续威胁逼胜）：在 VCF 基础上把「活三」纳入强制链
// ---------------------------------------------------------------------------

/// 对手是否存在能形成「四」的着法（即下一步可威胁成五）
fn opp_can_make_four(board: &Board, opp: Cell, renju: bool) -> bool {
    let opp_renju = renju && opp == Cell::Black;
    for (r, c) in gen_candidates(board) {
        if opp_renju && board.black_forbidden(r, c).is_some() {
            continue;
        }
        if shape_after(board, r, c, opp).fours >= 1 {
            return true;
        }
    }
    false
}

/// 当前盘面下，(nr,nc) 附近能落子形成「活四」的空点
fn open_four_points(board: &Board, side: Cell, nr: usize, nc: usize) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    for dr in -4i32..=4 {
        for dc in -4i32..=4 {
            let r = nr as i32 + dr;
            let c = nc as i32 + dc;
            if r < 0 || c < 0 || r >= BOARD_SIZE as i32 || c >= BOARD_SIZE as i32 {
                continue;
            }
            let (r, c) = (r as usize, c as usize);
            if board.grid[r][c] != Cell::Empty {
                continue;
            }
            if shape_after(board, r, c, side).open_four {
                out.push((r, c));
            }
        }
    }
    out
}

/// 活三的防守点：可形成活四的点 + 中心连续段两端的空点
fn three_defenses(board: &Board, side: Cell, r: usize, c: usize) -> Vec<(usize, usize)> {
    let mut defs = open_four_points(board, side, r, c);
    for (dr, dc) in DIRS {
        for sign in [1isize, -1isize] {
            let mut rr = r as isize + dr * sign;
            let mut cc = c as isize + dc * sign;
            while rr >= 0
                && cc >= 0
                && (rr as usize) < BOARD_SIZE
                && (cc as usize) < BOARD_SIZE
                && board.grid[rr as usize][cc as usize] == side
            {
                rr += dr * sign;
                cc += dc * sign;
            }
            if rr >= 0
                && cc >= 0
                && (rr as usize) < BOARD_SIZE
                && (cc as usize) < BOARD_SIZE
                && board.grid[rr as usize][cc as usize] == Cell::Empty
                && !defs.contains(&(rr as usize, cc as usize))
            {
                defs.push((rr as usize, cc as usize));
            }
        }
    }
    defs
}

fn vct_win(
    board: &mut Board,
    side: Cell,
    opp: Cell,
    depth: i32,
    renju: bool,
    budget: &mut Budget,
) -> Option<(usize, usize)> {
    if depth <= 0 || budget.expired() {
        return None;
    }
    budget.nodes += 1;

    let opp_renju = renju && opp == Cell::Black;

    // 对手已有成五威胁：我方无法抢胜
    if has_immediate_five(board, opp, opp_renju) {
        return None;
    }

    let cands = gen_candidates(board);

    // 自己直接成五
    for &(r, c) in &cands {
        if side == Cell::Black && renju && board.black_forbidden(r, c).is_some() {
            continue;
        }
        let run = board.max_run(r, c, side);
        if run >= 5 && !(side == Cell::Black && renju && run >= 6) {
            return Some((r, c));
        }
    }
    if depth == 1 {
        return None;
    }

    let mut wins: Vec<(usize, usize)> = Vec::new();
    let mut fours: Vec<(usize, usize)> = Vec::new();
    let mut threes: Vec<(usize, usize)> = Vec::new();
    for &(r, c) in &cands {
        if side == Cell::Black && renju && board.black_forbidden(r, c).is_some() {
            continue;
        }
        let sh = shape_after(board, r, c, side);
        if sh.five {
            continue;
        }
        if sh.open_four || sh.fours >= 2 {
            wins.push((r, c));
        } else if sh.fours == 1 {
            fours.push((r, c));
        } else if sh.open_threes >= 1 {
            threes.push((r, c));
        }
    }

    // 1) 活四 / 双四：无法阻挡
    if let Some(&m) = wins.first() {
        return Some(m);
    }

    // 2) 冲四：对手被迫堵，递归
    for &(r, c) in &fours {
        if budget.expired() {
            return None;
        }
        board.grid[r][c] = side;
        let comps = five_completions(board, side, r, c);
        let mut ok = false;
        if comps.len() >= 2 {
            ok = true;
        } else if comps.len() == 1 {
            let (br, bc) = comps[0];
            board.grid[br][bc] = opp;
            let opp_run = board.max_run(br, bc, opp);
            let opp_won = opp_run >= 5 && !(opp == Cell::Black && renju && opp_run >= 6);
            if !opp_won && vct_win(board, side, opp, depth - 1, renju, budget).is_some() {
                ok = true;
            }
            board.grid[br][bc] = Cell::Empty;
        }
        board.grid[r][c] = Cell::Empty;
        if ok {
            return Some((r, c));
        }
    }

    // 3) 活三：仅当对手无法以冲四反制；需对所有防守点均可取胜
    if !threes.is_empty() && !opp_can_make_four(board, opp, renju) {
        for &(r, c) in &threes {
            if budget.expired() {
                return None;
            }
            board.grid[r][c] = side;
            let defs = three_defenses(board, side, r, c);
            let mut all_win = !defs.is_empty();
            for &(dr_, dc_) in &defs {
                if !all_win || budget.expired() {
                    all_win = false;
                    break;
                }
                board.grid[dr_][dc_] = opp;
                let opp_run = board.max_run(dr_, dc_, opp);
                let opp_won = opp_run >= 5 && !(opp == Cell::Black && renju && opp_run >= 6);
                // 防守后必须存在 VCF 强制胜（更可靠，避免误报）
                let won = if opp_won {
                    false
                } else {
                    vcf_win(board, side, opp, depth, renju, budget).is_some()
                };
                board.grid[dr_][dc_] = Cell::Empty;
                if !won {
                    all_win = false;
                }
            }
            board.grid[r][c] = Cell::Empty;
            if all_win {
                return Some((r, c));
            }
        }
    }

    None
}

// ---------------------------------------------------------------------------
// Alpha-Beta 搜索引擎：完整棋型评估 + 置换表(Zobrist) + 迭代加深 + 杀手/历史排序
// ---------------------------------------------------------------------------

const INF: i64 = 1_000_000_000;
const WIN_SCORE: i64 = 100_000_000;

fn other_cell(c: Cell) -> Cell {
    match c {
        Cell::Black => Cell::White,
        Cell::White => Cell::Black,
        Cell::Empty => Cell::Empty,
    }
}

struct Zobrist {
    keys: Vec<[u64; 2]>,
}

fn splitmix(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

impl Zobrist {
    fn new() -> Self {
        let mut s = 0x1234_5678_9ABC_DEF0u64;
        let mut keys = Vec::with_capacity(BOARD_SIZE * BOARD_SIZE);
        for _ in 0..BOARD_SIZE * BOARD_SIZE {
            keys.push([splitmix(&mut s), splitmix(&mut s)]);
        }
        Zobrist { keys }
    }
    fn key(&self, idx: usize, color: Cell) -> u64 {
        let slot = if color == Cell::Black { 0 } else { 1 };
        self.keys[idx][slot]
    }
}

fn hash_board(board: &Board, zob: &Zobrist) -> u64 {
    let mut h = 0u64;
    for r in 0..BOARD_SIZE {
        for c in 0..BOARD_SIZE {
            match board.grid[r][c] {
                Cell::Empty => {}
                cell => h ^= zob.key(r * BOARD_SIZE + c, cell),
            }
        }
    }
    h
}

fn window_value(count: i64) -> i64 {
    match count {
        5 => 10_000_000,
        4 => 100_000,
        3 => 4_000,
        2 => 200,
        1 => 12,
        _ => 0,
    }
}

/// 统计一条线的 (黑分, 白分)，5 子窗口扫描 + 两端开放加权
fn score_line(cells: &[Cell]) -> (i64, i64) {
    let n = cells.len();
    if n < 5 {
        return (0, 0);
    }
    let mut bs = 0i64;
    let mut ws = 0i64;
    for w in 0..=n - 5 {
        let mut b = 0i64;
        let mut wh = 0i64;
        for k in 0..5 {
            match cells[w + k] {
                Cell::Black => b += 1,
                Cell::White => wh += 1,
                Cell::Empty => {}
            }
        }
        if (b > 0 && wh > 0) || (b == 0 && wh == 0) {
            continue;
        }
        let left_open = w > 0 && cells[w - 1] == Cell::Empty;
        let right_open = w + 5 < n && cells[w + 5] == Cell::Empty;
        let mult = 1 + left_open as i64 + right_open as i64;
        if b > 0 {
            bs += window_value(b) * mult;
        } else {
            ws += window_value(wh) * mult;
        }
    }
    (bs, ws)
}

/// 全盘评估，返回「side 方视角」的分差（side 总 - 对方总）
fn evaluate(board: &Board, side: Cell) -> i64 {
    let mut black = 0i64;
    let mut white = 0i64;
    let mut buf = [Cell::Empty; BOARD_SIZE];

    for r in 0..BOARD_SIZE {
        buf[..BOARD_SIZE].copy_from_slice(&board.grid[r]);
        let (b, w) = score_line(&buf[..BOARD_SIZE]);
        black += b;
        white += w;
    }
    for c in 0..BOARD_SIZE {
        for r in 0..BOARD_SIZE {
            buf[r] = board.grid[r][c];
        }
        let (b, w) = score_line(&buf[..BOARD_SIZE]);
        black += b;
        white += w;
    }
    for start in 0..BOARD_SIZE {
        let len = BOARD_SIZE - start;
        for i in 0..len {
            buf[i] = board.grid[i][start + i];
        }
        let (b, w) = score_line(&buf[..len]);
        black += b;
        white += w;
    }
    for start in 1..BOARD_SIZE {
        let len = BOARD_SIZE - start;
        for i in 0..len {
            buf[i] = board.grid[start + i][i];
        }
        let (b, w) = score_line(&buf[..len]);
        black += b;
        white += w;
    }
    for start in 0..BOARD_SIZE {
        let len = start + 1;
        for i in 0..len {
            buf[i] = board.grid[i][start - i];
        }
        let (b, w) = score_line(&buf[..len]);
        black += b;
        white += w;
    }
    for start in 1..BOARD_SIZE {
        let len = BOARD_SIZE - start;
        for i in 0..len {
            buf[i] = board.grid[start + i][BOARD_SIZE - 1 - i];
        }
        let (b, w) = score_line(&buf[..len]);
        black += b;
        white += w;
    }

    if side == Cell::Black {
        black - white
    } else {
        white - black
    }
}

fn run_value(n: usize) -> i64 {
    match n {
        5 => 1_000_000,
        4 => 50_000,
        3 => 3_000,
        2 => 200,
        1 => 10,
        _ => 0,
    }
}

/// 快速着法排序分：自身连续威胁 + 防守价值（O(1) 级）
fn order_score(board: &Board, r: usize, c: usize, side: Cell) -> i64 {
    let opp = other_cell(side);
    let mut s = 0i64;
    for (dr, dc) in DIRS {
        let own = 1
            + board.count_side(r, c, dr, dc, side)
            + board.count_side(r, c, -dr, -dc, side);
        let o = 1
            + board.count_side(r, c, dr, dc, opp)
            + board.count_side(r, c, -dr, -dc, opp);
        s += run_value(own) + run_value(o);
    }
    s
}

struct TTEntry {
    depth: i32,
    flag: i8, // 0=精确, 1=下界(beta 截断), 2=上界(alpha)
    score: i64,
    best: Option<(usize, usize)>,
}

struct Engine {
    renju: bool,
    zob: Zobrist,
    tt: std::collections::HashMap<u64, TTEntry>,
    killers: Vec<[Option<(usize, usize)>; 2]>,
    history: std::collections::HashMap<(usize, usize), i64>,
    nodes: u64,
    deadline: Instant,
    aborted: bool,
    max_depth: i32,
}

impl Engine {
    fn new(renju: bool, max_depth: i32, deadline: Instant) -> Self {
        Engine {
            renju,
            zob: Zobrist::new(),
            tt: std::collections::HashMap::new(),
            killers: vec![[None, None]; (max_depth + 2) as usize],
            history: std::collections::HashMap::new(),
            nodes: 0,
            deadline,
            aborted: false,
            max_depth,
        }
    }

    fn time_up(&self) -> bool {
        self.nodes % 2048 == 0 && Instant::now() >= self.deadline
    }

    fn order_moves(
        &self,
        board: &Board,
        side: Cell,
        ply: usize,
        width: usize,
        tt_best: Option<(usize, usize)>,
    ) -> Vec<(usize, usize)> {
        let opp = other_cell(side);
        let cands = gen_candidates(board);
        if cands.is_empty() {
            return cands;
        }
        let mut scored: Vec<(i64, (usize, usize))> = cands
            .iter()
            .filter(|&&(r, c)| {
                !(side == Cell::Black && self.renju && board.black_forbidden(r, c).is_some())
            })
            .map(|&(r, c)| {
                let mut s = 0i64;
                if would_win(board, r, c, side, self.renju) {
                    s += 50_000_000;
                } else if would_win(board, r, c, opp, self.renju) {
                    s += 5_000_000;
                }
                s += order_score(board, r, c, side);
                s += *self.history.get(&(r, c)).unwrap_or(&0);
                if let Some(k) = self.killers[ply][0] {
                    if k == (r, c) {
                        s += 800_000;
                    }
                }
                if let Some(k) = self.killers[ply][1] {
                    if k == (r, c) {
                        s += 500_000;
                    }
                }
                if Some((r, c)) == tt_best {
                    s += 40_000_000;
                }
                (s, (r, c))
            })
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0));
        scored.truncate(width);
        scored.into_iter().map(|(_, m)| m).collect()
    }

    fn negamax(
        &mut self,
        board: &mut Board,
        side: Cell,
        depth: i32,
        mut alpha: i64,
        beta: i64,
        hash: u64,
        ply: usize,
    ) -> i64 {
        if self.aborted {
            return 0;
        }
        self.nodes += 1;
        if self.time_up() {
            self.aborted = true;
            return 0;
        }

        let orig_alpha = alpha;
        let tt_best = if let Some(e) = self.tt.get(&hash) {
            if e.depth >= depth {
                match e.flag {
                    0 => return e.score,
                    1 => {
                        if e.score >= beta {
                            return e.score;
                        }
                    }
                    2 => {
                        if e.score <= alpha {
                            return e.score;
                        }
                    }
                    _ => {}
                }
            }
            e.best
        } else {
            None
        };

        if depth <= 0 {
            let v = evaluate(board, side);
            self.tt.insert(
                hash,
                TTEntry {
                    depth: 0,
                    flag: 0,
                    score: v,
                    best: None,
                },
            );
            return v;
        }

        let width = if ply == 0 {
            12
        } else if depth >= 4 {
            8
        } else {
            10
        };
        let moves = self.order_moves(board, side, ply, width, tt_best);
        if moves.is_empty() {
            return 0;
        }

        let opp = other_cell(side);
        let mut best_score = -INF;
        let mut best_move = None;
        let mut first = true;

        for &(r, c) in &moves {
            if would_win(board, r, c, side, self.renju) {
                let v = WIN_SCORE - ply as i64;
                self.tt.insert(
                    hash,
                    TTEntry {
                        depth,
                        flag: 0,
                        score: v,
                        best: Some((r, c)),
                    },
                );
                return v;
            }
            board.grid[r][c] = side;
            let nh = hash ^ self.zob.key(r * BOARD_SIZE + c, side);
            let v = if first {
                -self.negamax(board, opp, depth - 1, -beta, -alpha, nh, ply + 1)
            } else {
                let s = -self.negamax(board, opp, depth - 1, -alpha - 1, -alpha, nh, ply + 1);
                if !self.aborted && s > alpha && s < beta {
                    -self.negamax(board, opp, depth - 1, -beta, -s, nh, ply + 1)
                } else {
                    s
                }
            };
            board.grid[r][c] = Cell::Empty;
            first = false;
            if self.aborted {
                return 0;
            }

            if v > best_score {
                best_score = v;
                best_move = Some((r, c));
                if v > alpha {
                    alpha = v;
                }
            }
            if alpha >= beta {
                if ply < self.killers.len() {
                    let k = &mut self.killers[ply];
                    if k[0] != Some((r, c)) {
                        k[1] = k[0];
                        k[0] = Some((r, c));
                    }
                }
                *self.history.entry((r, c)).or_insert(0) += (depth as i64) * (depth as i64);
                break;
            }
        }

        let flag = if best_score <= orig_alpha {
            2
        } else if best_score >= beta {
            1
        } else {
            0
        };
        let keep = match self.tt.get(&hash) {
            Some(e) => e.depth <= depth,
            None => true,
        };
        if keep {
            self.tt.insert(
                hash,
                TTEntry {
                    depth,
                    flag,
                    score: best_score,
                    best: best_move,
                },
            );
        }
        best_score
    }

    fn search_root(&mut self, board: &mut Board, side: Cell) -> Option<(usize, usize)> {
        let hash = hash_board(board, &self.zob);
        let opp = other_cell(side);
        let mut root_moves = self.order_moves(board, side, 0, 14, None);
        if root_moves.is_empty() {
            return None;
        }
        let mut best = Some(root_moves[0]);

        for depth in 1..=self.max_depth {
            self.aborted = false;
            let mut alpha = -INF;
            let beta = INF;
            let mut local_best: Option<(usize, usize)> = None;
            let mut first = true;
            for &(r, c) in &root_moves {
                board.grid[r][c] = side;
                let nh = hash ^ self.zob.key(r * BOARD_SIZE + c, side);
                let v = if first {
                    -self.negamax(board, opp, depth - 1, -beta, -alpha, nh, 1)
                } else {
                    let s = -self.negamax(board, opp, depth - 1, -alpha - 1, -alpha, nh, 1);
                    if !self.aborted && s > alpha && s < beta {
                        -self.negamax(board, opp, depth - 1, -beta, -s, nh, 1)
                    } else {
                        s
                    }
                };
                board.grid[r][c] = Cell::Empty;
                first = false;
                if self.aborted {
                    break;
                }
                if v > alpha || local_best.is_none() {
                    alpha = v;
                    local_best = Some((r, c));
                }
            }
            if self.aborted {
                break;
            }
            if let Some(b) = local_best {
                best = Some(b);
                if let Some(pos) = root_moves.iter().position(|&m| m == b) {
                    let m = root_moves.remove(pos);
                    root_moves.insert(0, m);
                }
            }
            if alpha.abs() > WIN_SCORE / 2 {
                break;
            }
        }
        best
    }
}

struct Ai {
    rng: u64,
}

impl Ai {
    fn new() -> Self {
        Ai {
            rng: 0x9E37_79B9_7F4A_7C15,
        }
    }

    fn next_rand(&mut self) -> u64 {
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng = x;
        x
    }

    fn candidates(&self, board: &Board) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        for r in 0..BOARD_SIZE {
            for c in 0..BOARD_SIZE {
                if board.grid[r][c] != Cell::Empty {
                    continue;
                }
                if self.has_neighbor(board, r, c, 2) {
                    out.push((r, c));
                }
            }
        }
        if out.is_empty() && board.grid[BOARD_SIZE / 2][BOARD_SIZE / 2] == Cell::Empty {
            out.push((BOARD_SIZE / 2, BOARD_SIZE / 2));
        }
        out
    }

    fn has_neighbor(&self, board: &Board, row: usize, col: usize, radius: isize) -> bool {
        for dr in -radius..=radius {
            for dc in -radius..=radius {
                if dr == 0 && dc == 0 {
                    continue;
                }
                let r = row as isize + dr;
                let c = col as isize + dc;
                if r >= 0 && c >= 0 && (r as usize) < BOARD_SIZE && (c as usize) < BOARD_SIZE
                    && board.grid[r as usize][c as usize] != Cell::Empty
                {
                    return true;
                }
            }
        }
        false
    }

    fn best_by_attack(board: &Board, cells: &[(usize, usize)], cell: Cell) -> (usize, usize) {
        let mut best = cells[0];
        let mut best_v = i64::MIN;
        for &(r, c) in cells {
            let v = attack_score(board, r, c, cell);
            if v > best_v {
                best_v = v;
                best = (r, c);
            }
        }
        best
    }

    fn best_move(
        &mut self,
        board: &Board,
        ai_cell: Cell,
        opponent: Cell,
        difficulty: Difficulty,
        renju: bool,
    ) -> Option<(usize, usize)> {
        let mut cands = self.candidates(board);
        if cands.is_empty() {
            return Some((BOARD_SIZE / 2, BOARD_SIZE / 2));
        }

        if ai_cell == Cell::Black && renju {
            let filtered: Vec<(usize, usize)> = cands
                .iter()
                .copied()
                .filter(|&(r, c)| board.black_forbidden(r, c).is_none())
                .collect();
            if !filtered.is_empty() {
                cands = filtered;
            }
        }

        if difficulty == Difficulty::Easy {
            return self.easy(board, ai_cell, opponent, &cands);
        }

        // 1) 自己能成五直接获胜
        for &(r, c) in &cands {
            if is_win_shape(&shape_after(board, r, c, ai_cell), ai_cell, renju) {
                return Some((r, c));
            }
        }
        // 2) 对手能成五必堵（否则无法安心进攻）
        let opp_renju = renju && opponent == Cell::Black;
        let opp_wins: Vec<(usize, usize)> = cands
            .iter()
            .copied()
            .filter(|&(r, c)| {
                is_win_shape(&shape_after(board, r, c, opponent), opponent, opp_renju)
            })
            .collect();
        if !opp_wins.is_empty() {
            return Some(Self::best_by_attack(board, &opp_wins, opponent));
        }
        // 3) VCF 强制胜利搜索（连续冲四逼胜）
        if let Some(m) = self.try_vcf(board, ai_cell, opponent, difficulty, renju) {
            return Some(m);
        }
        // 3b) VCT 连续威胁逼胜（活三也纳入强制链）
        if let Some(m) = self.try_vct(board, ai_cell, opponent, difficulty, renju) {
            return Some(m);
        }
        // 4) 战术级联：活四/双四/四三/双活三/冲四，以及防守对手的强制威胁
        if let Some(m) = self.cascade(board, ai_cell, opponent, &cands, renju) {
            return Some(m);
        }
        // 5) Alpha-Beta 迭代加深搜索（全盘攻防，自然涵盖 VCT 类连续威胁）
        self.search(board, ai_cell, difficulty, renju)
    }

    /// VCF 入口（克隆棋盘，不污染真实棋局）
    fn try_vcf(
        &self,
        board: &Board,
        ai_cell: Cell,
        opponent: Cell,
        difficulty: Difficulty,
        renju: bool,
    ) -> Option<(usize, usize)> {
        let (depth, ms) = match difficulty {
            Difficulty::Hard => (12i32, 300u64),
            Difficulty::Medium => (6, 150),
            Difficulty::Easy => return None,
        };
        let mut b = board.clone();
        let mut budget = Budget::new(ms);
        vcf_win(&mut b, ai_cell, opponent, depth, renju, &mut budget)
    }

    /// VCT 入口（克隆棋盘，不污染真实棋局）
    fn try_vct(
        &self,
        board: &Board,
        ai_cell: Cell,
        opponent: Cell,
        difficulty: Difficulty,
        renju: bool,
    ) -> Option<(usize, usize)> {
        let (depth, ms) = match difficulty {
            Difficulty::Hard => (10i32, 300u64),
            Difficulty::Medium => (6, 120),
            Difficulty::Easy => return None,
        };
        let mut b = board.clone();
        let mut budget = Budget::new(ms);
        vct_win(&mut b, ai_cell, opponent, depth, renju, &mut budget)
    }

    /// 战术级联：进攻优先的强制/威胁棋识别
    fn cascade(
        &self,
        board: &Board,
        ai_cell: Cell,
        opponent: Cell,
        cands: &[(usize, usize)],
        renju: bool,
    ) -> Option<(usize, usize)> {
        let opp_renju = renju && opponent == Cell::Black;

        let mut my_win: Option<(usize, usize)> = None;
        let mut opp_wins: Vec<(usize, usize)> = Vec::new();
        let mut my_forced: Vec<(usize, usize)> = Vec::new();
        let mut my_d3: Vec<(usize, usize)> = Vec::new();
        let mut my_four: Vec<(usize, usize)> = Vec::new();
        let mut opp_forced: Vec<(usize, usize)> = Vec::new();

        for &(r, c) in cands {
            let me = shape_after(board, r, c, ai_cell);
            let op = shape_after(board, r, c, opponent);

            if is_win_shape(&me, ai_cell, renju) {
                my_win = Some((r, c));
            }
            if is_win_shape(&op, opponent, opp_renju) {
                opp_wins.push((r, c));
            }
            if forced_win_shape(&me) {
                my_forced.push((r, c));
            } else if double_three_shape(&me) {
                my_d3.push((r, c));
            } else if me.fours >= 1 {
                my_four.push((r, c));
            }
            if forced_win_shape(&op) {
                opp_forced.push((r, c));
            }
        }

        if let Some(m) = my_win {
            return Some(m);
        }
        if !opp_wins.is_empty() {
            return Some(Self::best_by_attack(board, &opp_wins, opponent));
        }
        if !my_forced.is_empty() {
            return Some(Self::best_by_attack(board, &my_forced, ai_cell));
        }
        if !opp_forced.is_empty() {
            return Some(Self::best_by_attack(board, &opp_forced, opponent));
        }
        if !my_d3.is_empty() {
            return Some(Self::best_by_attack(board, &my_d3, ai_cell));
        }
        if !my_four.is_empty() {
            return Some(Self::best_by_attack(board, &my_four, ai_cell));
        }
        None
    }

    fn easy(
        &mut self,
        board: &Board,
        ai_cell: Cell,
        opponent: Cell,
        cands: &[(usize, usize)],
    ) -> Option<(usize, usize)> {
        let mut best = cands[0];
        let mut best_v = f64::MIN;
        for &(r, c) in cands {
            let me = attack_score(board, r, c, ai_cell) as f64;
            let de = attack_score(board, r, c, opponent) as f64;
            let noise = (self.next_rand() % 1000) as f64 / 1000.0 * 600.0;
            let v = me + 0.4 * de + noise;
            if v > best_v {
                best_v = v;
                best = (r, c);
            }
        }
        Some(best)
    }

    /// Alpha-Beta 迭代加深搜索（全盘攻防），限时返回
    fn search(
        &self,
        board: &Board,
        ai_cell: Cell,
        difficulty: Difficulty,
        renju: bool,
    ) -> Option<(usize, usize)> {
        let (max_depth, ms) = match difficulty {
            Difficulty::Medium => (3i32, 180u64),
            Difficulty::Hard => (6, 800),
            Difficulty::Easy => (2, 60),
        };
        let deadline = Instant::now() + Duration::from_millis(ms);
        let mut b = board.clone();
        let mut eng = Engine::new(renju, max_depth, deadline);
        eng.search_root(&mut b, ai_cell)
            .or_else(|| Some((BOARD_SIZE / 2, BOARD_SIZE / 2)))
    }
}

// ---------------------------------------------------------------------------
// 音效（合成 + 渐入包络，与落子动画同步）
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum Tone {
    Place,
    Win,
    Forbidden,
    Undo,
}

struct Sound {
    _stream: OutputStream,
    handle: OutputStreamHandle,
}

impl Sound {
    fn new() -> Option<Sound> {
        match OutputStream::try_default() {
            Ok((stream, handle)) => Some(Sound {
                _stream: stream,
                handle,
            }),
            Err(_) => None,
        }
    }

    fn play(&self, tone: Tone) {
        // (频率, 时长ms, 音量, 渐入ms)
        let (freq, ms, vol, attack_ms) = match tone {
            Tone::Place => (440.0f32, 120u32, 0.18f32, 90.0f32),
            Tone::Win => (988.0, 320, 0.22, 40.0),
            Tone::Forbidden => (150.0, 220, 0.22, 30.0),
            Tone::Undo => (330.0, 80, 0.14, 20.0),
        };

        let sr = 44_100u32;
        let dur = ms as f32 / 1000.0;
        let n = (sr as f32 * dur) as usize;
        let attack = attack_ms / 1000.0;

        let mut data: Vec<f32> = Vec::with_capacity(n);
        for i in 0..n {
            let t = i as f32 / sr as f32;
            let a = if attack > 0.0 {
                (t / attack).min(1.0)
            } else {
                1.0
            };
            let release = (1.0 - t / dur).clamp(0.0, 1.0);
            let env = a * release.sqrt();
            let sample = (2.0 * std::f32::consts::PI * freq * t).sin() * env * vol;
            data.push(sample);
        }

        if let Ok(sink) = Sink::try_new(&self.handle) {
            sink.append(SamplesBuffer::new(1u16, sr, data));
            sink.detach();
        }
    }
}

// ---------------------------------------------------------------------------
// 应用状态
// ---------------------------------------------------------------------------

enum MoveResult {
    Ok,
    Rejected,
    Forbidden(&'static str),
    GameOver,
}

struct App {
    board: Board,
    current: Player,
    state: GameState,

    mode: GameMode,
    difficulty: Difficulty,
    renju: bool,

    human: Cell,

    ai: Ai,
    sound: Option<Sound>,
    sound_enabled: bool,

    last_move: Option<(usize, usize)>,
    anim: Option<(usize, usize, Instant)>,
    message: Option<String>,

    /// 计时
    black_time: f64,
    white_time: f64,
    turn_started: Instant,

    /// 每步限时
    move_limit_enabled: bool,
    move_limit_secs: f64,

    /// AI 思考/搜索：延时启动 + 后台线程结果通道
    ai_started_at: Option<Instant>,
    ai_spawned: bool,
    ai_rx: Option<std::sync::mpsc::Receiver<(usize, usize)>>,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        setup_fonts(&cc.egui_ctx);
        App {
            board: Board::new(),
            current: Player::Black,
            state: GameState::Playing,
            mode: GameMode::VsAi,
            difficulty: Difficulty::Hard,
            renju: false,
            human: Cell::Black,
            ai: Ai::new(),
            sound: Sound::new(),
            sound_enabled: true,
            last_move: None,
            anim: None,
            message: None,
            black_time: 0.0,
            white_time: 0.0,
            turn_started: Instant::now(),
            move_limit_enabled: false,
            move_limit_secs: 30.0,
            ai_started_at: None,
            ai_spawned: false,
            ai_rx: None,
        }
    }

    fn play(&self, tone: Tone) {
        if self.sound_enabled {
            if let Some(s) = &self.sound {
                s.play(tone);
            }
        }
    }

    fn new_game(&mut self) {
        self.board = Board::new();
        self.state = GameState::Playing;
        self.current = Player::Black;
        self.last_move = None;
        self.anim = None;
        self.message = None;
        self.black_time = 0.0;
        self.white_time = 0.0;
        self.turn_started = Instant::now();
        self.ai_started_at = None;
        self.ai_spawned = false;
        self.ai_rx = None;
    }

    fn try_place(&mut self, row: usize, col: usize) -> MoveResult {
        if self.state != GameState::Playing {
            return MoveResult::GameOver;
        }
        if !self.board.is_empty(row, col) {
            return MoveResult::Rejected;
        }

        let mover = self.current.cell();
        let is_black = mover == Cell::Black;

        if is_black && self.renju {
            if let Some(reason) = self.board.black_forbidden(row, col) {
                return MoveResult::Forbidden(reason);
            }
        }

        self.board.place(row, col, mover);
        self.last_move = Some((row, col));
        self.anim = Some((row, col, Instant::now()));

        let now = Instant::now();
        let dt = now.duration_since(self.turn_started).as_secs_f64();
        match mover {
            Cell::Black => self.black_time += dt,
            Cell::White => self.white_time += dt,
            Cell::Empty => {}
        }
        self.turn_started = now;

        let run = self.board.max_run(row, col, mover);
        let win = if is_black && self.renju {
            run == 5
        } else {
            run >= 5
        };

        if win {
            self.state = GameState::Won(mover);
            self.play(Tone::Win);
        } else if self.board.is_full() {
            self.state = GameState::Draw;
            self.play(Tone::Place);
        } else {
            self.current = self.current.opponent();
            self.play(Tone::Place);
        }

        MoveResult::Ok
    }

    fn undo(&mut self) {
        if self.board.history.is_empty() {
            return;
        }
        if self.mode == GameMode::VsAi {
            self.board.undo();
            if self.board.history.len() % 2 == 1 {
                self.board.undo();
            }
        } else {
            self.board.undo();
        }

        self.state = GameState::Playing;
        self.message = None;
        self.current = match self.board.history.last() {
            None => Player::Black,
            Some(&(_, _, cell)) => player_of(cell).opponent(),
        };
        self.last_move = self.board.last_pos();
        self.anim = None;
        self.ai_started_at = None;
        self.ai_spawned = false;
        self.ai_rx = None;
        self.turn_started = Instant::now();
        self.play(Tone::Undo);
    }

    fn human_can_play(&self) -> bool {
        if self.state != GameState::Playing {
            return false;
        }
        match self.mode {
            GameMode::TwoPlayer => true,
            GameMode::VsAi => self.current.cell() == self.human,
        }
    }

    fn ai_delay_ms(&self) -> u64 {
        let base: u64 = match self.difficulty {
            Difficulty::Easy => 200,
            Difficulty::Medium => 350,
            Difficulty::Hard => 550,
        };
        let jitter = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_millis())
            .unwrap_or(0)
            % 300;
        base + jitter as u64
    }

    fn ai_turn(&mut self) {
        if self.mode != GameMode::VsAi
            || self.state != GameState::Playing
            || self.current.cell() == self.human
        {
            self.ai_started_at = None;
            self.ai_spawned = false;
            self.ai_rx = None;
            return;
        }

        let now = Instant::now();
        let start = match self.ai_started_at {
            Some(t) => t,
            None => {
                self.ai_started_at = Some(now);
                now
            }
        };

        // 延时后启动后台搜索线程（给人类落子动画留出时间，也模拟思考）
        if !self.ai_spawned && now.duration_since(start) >= Duration::from_millis(self.ai_delay_ms())
        {
            let board = self.board.clone();
            let side = self.current.cell();
            let opp = self.human;
            let diff = self.difficulty;
            let renju = self.renju;
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let mut ai = Ai::new();
                if let Some(mv) = ai.best_move(&board, side, opp, diff, renju) {
                    let _ = tx.send(mv);
                }
            });
            self.ai_rx = Some(rx);
            self.ai_spawned = true;
        }

        // 轮询搜索结果
        let outcome = match &self.ai_rx {
            Some(rx) => Some(rx.try_recv()),
            None => None,
        };
        match outcome {
            Some(Ok((r, c))) => {
                self.ai_started_at = None;
                self.ai_spawned = false;
                self.ai_rx = None;
                self.try_place(r, c);
            }
            Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => {
                // 线程意外结束：主线程兜底算一手
                self.ai_started_at = None;
                self.ai_spawned = false;
                self.ai_rx = None;
                let ai_cell = self.current.cell();
                if let Some((r, c)) = self.ai.best_move(
                    &self.board,
                    ai_cell,
                    self.human,
                    self.difficulty,
                    self.renju,
                ) {
                    self.try_place(r, c);
                }
            }
            _ => {}
        }
    }

    // -----------------------------------------------------------------------
    // UI
    // -----------------------------------------------------------------------

    fn top_panel(&mut self, ui: &mut egui::Ui) {
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.heading("五子棋");
            ui.separator();

            if ui.button("新游戏").clicked() {
                self.new_game();
            }
            if ui
                .add_enabled(!self.board.history.is_empty(), egui::Button::new("悔棋"))
                .clicked()
            {
                self.undo();
            }
            ui.separator();

            let mut mode = self.mode;
            egui::ComboBox::from_label("模式")
                .selected_text(match self.mode {
                    GameMode::VsAi => "人机对战",
                    GameMode::TwoPlayer => "双人对战",
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut mode, GameMode::VsAi, "人机对战");
                    ui.selectable_value(&mut mode, GameMode::TwoPlayer, "双人对战");
                });
            if mode != self.mode {
                self.mode = mode;
                self.new_game();
            }

            if self.mode == GameMode::VsAi {
                let mut diff = self.difficulty;
                egui::ComboBox::from_label("Ai")
                    .selected_text(self.difficulty.label())
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut diff, Difficulty::Easy, "简单");
                        ui.selectable_value(&mut diff, Difficulty::Medium, "普通");
                        ui.selectable_value(&mut diff, Difficulty::Hard, "困难");
                    });
                self.difficulty = diff;
            }

            ui.separator();
            ui.checkbox(&mut self.renju, "禁手规则（黑）");
            ui.checkbox(&mut self.sound_enabled, "音效");
        });
        ui.add_space(2.0);
        ui.horizontal_wrapped(|ui| {
            ui.checkbox(&mut self.move_limit_enabled, "每步限时");
            ui.add_enabled(
                self.move_limit_enabled,
                egui::DragValue::new(&mut self.move_limit_secs)
                    .speed(1.0)
                    .range(5.0..=180.0)
                    .suffix(" 秒"),
            );
        });
        ui.add_space(4.0);
    }

    fn status_panel(&mut self, ui: &mut egui::Ui) {
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            match self.state {
                GameState::Playing => {
                    let who = if self.mode == GameMode::TwoPlayer {
                        self.current.name().to_string()
                    } else if self.current.cell() == self.human {
                        "你".to_string()
                    } else {
                        "电脑".to_string()
                    };
                    ui.label(format!(
                        "轮到 {}（{}）",
                        who,
                        cell_symbol(self.current.cell())
                    ));
                }
                GameState::Won(cell) => {
                    let who = if self.mode == GameMode::TwoPlayer {
                        player_of(cell).name().to_string()
                    } else if cell == self.human {
                        "你".to_string()
                    } else {
                        "电脑".to_string()
                    };
                    ui.label(format!("{} 获胜！🎉", who));
                }
                GameState::Draw => {
                    ui.label("平局！");
                }
            }

            ui.separator();

            let live = Instant::now()
                .duration_since(self.turn_started)
                .as_secs_f64();
            let (bk, wt) = match self.state {
                GameState::Playing if self.current == Player::Black => {
                    (self.black_time + live, self.white_time)
                }
                GameState::Playing if self.current == Player::White => {
                    (self.black_time, self.white_time + live)
                }
                _ => (self.black_time, self.white_time),
            };
            ui.label(format!("● 黑 {:>5}   ○ 白 {:>5}", fmt_time(bk), fmt_time(wt)));

            if self.move_limit_enabled && self.state == GameState::Playing {
                let remain = (self.move_limit_secs - live).max(0.0);
                let color = if remain < 5.0 {
                    egui::Color32::from_rgb(200, 60, 60)
                } else {
                    ui.style().visuals.text_color()
                };
                ui.separator();
                ui.colored_label(color, format!("本步剩余 {:.0}s", remain.ceil()));
            }

            if let Some(msg) = &self.message {
                ui.separator();
                ui.colored_label(egui::Color32::from_rgb(200, 60, 60), msg);
            }
        });
        ui.add_space(4.0);
    }

    fn draw_board(&mut self, ui: &mut egui::Ui) {
        let available = ui.available_size();
        let side = available.x.min(available.y);
        let cell_size = side / BOARD_SIZE as f32;

        let (response, painter) =
            ui.allocate_painter(egui::vec2(side, side), egui::Sense::click());
        let origin = response.rect.min;

        painter.rect_filled(response.rect, 0.0, egui::Color32::from_rgb(222, 184, 135));

        let grid_color = egui::Color32::from_rgb(60, 60, 60);
        for i in 0..BOARD_SIZE {
            let x = origin.x + (i as f32 + 0.5) * cell_size;
            let y = origin.y + (i as f32 + 0.5) * cell_size;
            painter.line_segment(
                [
                    egui::pos2(origin.x + 0.5 * cell_size, y),
                    egui::pos2(origin.x + (BOARD_SIZE as f32 - 0.5) * cell_size, y),
                ],
                egui::Stroke::new(1.0_f32, grid_color),
            );
            painter.line_segment(
                [
                    egui::pos2(x, origin.y + 0.5 * cell_size),
                    egui::pos2(x, origin.y + (BOARD_SIZE as f32 - 0.5) * cell_size),
                ],
                egui::Stroke::new(1.0_f32, grid_color),
            );
        }

        for &(sr, sc) in &[(3, 3), (3, 11), (11, 3), (11, 11), (7, 7)] {
            let center = egui::pos2(
                origin.x + (sc as f32 + 0.5) * cell_size,
                origin.y + (sr as f32 + 0.5) * cell_size,
            );
            painter.circle_filled(center, 3.5, grid_color);
        }

        if self.human_can_play() {
            if let Some(pos) = response.hover_pos() {
                let col = ((pos.x - origin.x) / cell_size).floor();
                let row = ((pos.y - origin.y) / cell_size).floor();
                if col >= 0.0 && row >= 0.0 {
                    let (row, col) = (row as usize, col as usize);
                    if self.board.in_bounds(row, col) && self.board.is_empty(row, col) {
                        let center = egui::pos2(
                            origin.x + (col as f32 + 0.5) * cell_size,
                            origin.y + (row as f32 + 0.5) * cell_size,
                        );
                        painter.circle_filled(
                            center,
                            cell_size * 0.42,
                            egui::Color32::from_rgba_unmultiplied(0, 0, 0, 40),
                        );
                    }
                }
            }
        }

        for r in 0..BOARD_SIZE {
            for c in 0..BOARD_SIZE {
                let cell = self.board.grid[r][c];
                if cell == Cell::Empty {
                    continue;
                }
                let center = egui::pos2(
                    origin.x + (c as f32 + 0.5) * cell_size,
                    origin.y + (r as f32 + 0.5) * cell_size,
                );
                let mut radius = cell_size * 0.42;

                if let Some((ar, ac, t0)) = self.anim {
                    if ar == r && ac == c {
                        let t =
                            (t0.elapsed().as_secs_f32() / (ANIM_MS / 1000.0)).min(1.0);
                        radius *= ease_out_back(t).max(0.0);
                    }
                }

                match cell {
                    Cell::Black => {
                        painter.circle_filled(center, radius, egui::Color32::BLACK);
                    }
                    Cell::White => {
                        painter.circle_filled(center, radius, egui::Color32::WHITE);
                        painter.circle_stroke(
                            center,
                            radius,
                            egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(120, 120, 120)),
                        );
                    }
                    Cell::Empty => {}
                }
            }
        }

        if let Some((lr, lc)) = self.last_move {
            let center = egui::pos2(
                origin.x + (lc as f32 + 0.5) * cell_size,
                origin.y + (lr as f32 + 0.5) * cell_size,
            );
            painter.circle_stroke(
                center,
                cell_size * 0.18,
                egui::Stroke::new(2.0_f32, egui::Color32::from_rgb(220, 40, 40)),
            );
        }

        if self.human_can_play() {
            if let Some(pos) = response.interact_pointer_pos() {
                if response.clicked() {
                    let col = ((pos.x - origin.x) / cell_size).floor();
                    let row = ((pos.y - origin.y) / cell_size).floor();
                    if col >= 0.0 && row >= 0.0 {
                        let (row, col) = (row as usize, col as usize);
                        match self.try_place(row, col) {
                            MoveResult::Ok => self.message = None,
                            MoveResult::Forbidden(reason) => {
                                self.message = Some(format!("{}，不能在此落子！", reason));
                                self.play(Tone::Forbidden);
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    fn check_timeout(&mut self) {
        if !self.move_limit_enabled || self.state != GameState::Playing {
            return;
        }
        let live = Instant::now()
            .duration_since(self.turn_started)
            .as_secs_f64();
        if live < self.move_limit_secs {
            return;
        }
        let loser = self.current.cell();
        let loser_is_human = match self.mode {
            GameMode::TwoPlayer => true,
            GameMode::VsAi => loser == self.human,
        };
        if loser_is_human {
            let winner = player_of(loser).opponent().cell();
            self.state = GameState::Won(winner);
            let name = if self.mode == GameMode::TwoPlayer {
                player_of(loser).name().to_string()
            } else {
                "你".to_string()
            };
            self.message = Some(format!("{} 超时判负", name));
            self.play(Tone::Forbidden);
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.ai_turn();
        self.check_timeout();

        egui::TopBottomPanel::top("top").show(ctx, |ui| self.top_panel(ui));
        egui::TopBottomPanel::bottom("status").show(ctx, |ui| self.status_panel(ui));
        egui::CentralPanel::default().show(ctx, |ui| self.draw_board(ui));

        let animating = self
            .anim
            .map(|(_, _, t0)| t0.elapsed().as_secs_f32() < ANIM_MS / 1000.0)
            .unwrap_or(false);

        if self.state == GameState::Playing || animating {
            let mut wait = if animating {
                Duration::from_millis(16)
            } else {
                Duration::from_millis(200)
            };
            // AI 思考/搜索期间更频繁地轮询结果
            if self.ai_started_at.is_some() {
                wait = Duration::from_millis(30);
            }
            ctx.request_repaint_after(wait);
        }
    }
}

fn cell_symbol(cell: Cell) -> char {
    match cell {
        Cell::Black => '●',
        Cell::White => '○',
        Cell::Empty => '·',
    }
}

fn fmt_time(secs: f64) -> String {
    let total = secs.max(0.0) as u64;
    format!("{:02}:{:02}", total / 60, total % 60)
}

/// 带轻微回弹的缓出曲线，t∈[0,1] → ≈[0,1]
fn ease_out_back(t: f32) -> f32 {
    let c1 = 1.70158f32;
    let c3 = c1 + 1.0;
    let u = t - 1.0;
    1.0 + c3 * u * u * u + c1 * u * u
}

// ---------------------------------------------------------------------------
// 中文字体：egui 默认字体不含 CJK，需从系统加载一个中文字体作为回退
// ---------------------------------------------------------------------------

fn setup_fonts(ctx: &egui::Context) {
    let Some(bytes) = load_cjk_font() else {
        eprintln!("[gomoku] 未找到系统中文字体，界面中文可能显示为方框。");
        return;
    };

    let mut fonts = egui::FontDefinitions::default();
    fonts
        .font_data
        .insert("cjk".to_owned(), egui::FontData::from_owned(bytes));

    // 作为回退追加到两个字体族：拉丁仍用默认字体，缺失的 CJK 字形回退到中文字体
    for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        fonts
            .families
            .entry(family)
            .or_default()
            .push("cjk".to_owned());
    }

    ctx.set_fonts(fonts);
}

/// 用 ab_glyph（epaint 同款解析器）预验证字体可被解析，避免 egui 首帧 panic。
fn font_ok(bytes: &[u8]) -> bool {
    ab_glyph::FontArc::try_from_vec(bytes.to_vec()).is_ok()
}

/// 依次尝试常见系统中文字体路径，找不到再扫描字体目录。
fn load_cjk_font() -> Option<Vec<u8>> {
    let candidates = [
        // Windows
        "C:\\Windows\\Fonts\\msyh.ttc",
        "C:\\Windows\\Fonts\\msyhbd.ttc",
        "C:\\Windows\\Fonts\\simhei.ttf",
        "C:\\Windows\\Fonts\\simsun.ttc",
        "C:\\Windows\\Fonts\\Deng.ttf",
        // macOS
        "/System/Library/Fonts/PingFang.ttc",
        "/System/Library/Fonts/Hiragino Sans GB.ttc",
        "/Library/Fonts/Arial Unicode.ttf",
        // Linux
        "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/noto-cjk/NotoSansCJK-Light.ttc",
        "/usr/share/fonts/noto-cjk/NotoSerifCJK-Regular.ttc",
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/opentype/noto/NotoSansCJKsc-Regular.otf",
        "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/opentype/noto/NotoSerifCJK-Regular.ttc",
        "/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc",
        "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
        "/usr/share/fonts/truetype/arphic/uming.ttc",
        "/usr/share/fonts/truetype/droid/DroidSansFallbackFull.ttf",
    ];
    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            if font_ok(&bytes) {
                return Some(bytes);
            }
        }
    }

    // 兜底：扫描常见字体根目录，按关键词匹配
    for root in ["/usr/share/fonts", "/usr/local/share/fonts"] {
        if let Some(bytes) = scan_font_dir(std::path::Path::new(root)) {
            return Some(bytes);
        }
    }
    None
}

fn scan_font_dir(dir: &std::path::Path) -> Option<Vec<u8>> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            subdirs.push(path);
            continue;
        }
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_lowercase();
        let ext_ok = name.ends_with(".ttf")
            || name.ends_with(".otf")
            || name.ends_with(".ttc")
            || name.ends_with(".otc");
        let keyword = name.contains("cjk")
            || name.contains("wqy")
            || name.contains("notosanssc")
            || name.contains("notosanscjk")
            || name.contains("sourcehansans")
            || name.contains("droidsansfallback")
            || name.contains("uming")
            || name.contains("ukai")
            || name.contains("simsun")
            || name.contains("msyh");
        if ext_ok && keyword {
            if let Ok(bytes) = std::fs::read(&path) {
                if font_ok(&bytes) {
                    return Some(bytes);
                }
            }
        }
    }
    for sub in subdirs {
        if let Some(bytes) = scan_font_dir(&sub) {
            return Some(bytes);
        }
    }
    None
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([760.0, 860.0])
            .with_title("五子棋"),
        ..Default::default()
    };
    eframe::run_native(
        "五子棋",
        options,
        Box::new(|cc| Ok(Box::new(App::new(cc)))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn board_with(cells: &[(usize, usize, Cell)]) -> Board {
        let mut b = Board::new();
        for &(r, c, cell) in cells {
            b.place(r, c, cell);
        }
        b
    }

    #[test]
    fn detects_five_in_row() {
        let cells: Vec<_> = (3..8).map(|c| (7, c, Cell::Black)).collect();
        let b = board_with(&cells);
        assert_eq!(b.max_run(7, 6, Cell::Black), 5);
    }

    #[test]
    fn diagonal_five() {
        let cells: Vec<_> = (0..5).map(|k| (2 + k, 2 + k, Cell::White)).collect();
        let b = board_with(&cells);
        assert_eq!(b.max_run(4, 4, Cell::White), 5);
    }

    #[test]
    fn five_is_allowed_not_forbidden() {
        let cells: Vec<_> = (3..7).map(|c| (7, c, Cell::Black)).collect();
        let b = board_with(&cells);
        assert_eq!(b.black_forbidden(7, 7), None);
    }

    #[test]
    fn overline_is_forbidden() {
        let cells: Vec<_> = (4..9).map(|c| (7, c, Cell::Black)).collect();
        let b = board_with(&cells);
        assert_eq!(b.black_forbidden(7, 9), Some("长连禁手"));
    }

    #[test]
    fn double_three_is_forbidden() {
        let cells = [
            (7, 5, Cell::Black),
            (7, 6, Cell::Black),
            (5, 7, Cell::Black),
            (6, 7, Cell::Black),
        ];
        let b = board_with(&cells);
        assert_eq!(b.black_forbidden(7, 7), Some("三三禁手"));
    }

    #[test]
    fn double_four_is_forbidden() {
        let cells = [
            (7, 4, Cell::Black),
            (7, 5, Cell::Black),
            (7, 6, Cell::Black),
            (5, 7, Cell::Black),
            (6, 7, Cell::Black),
            (8, 7, Cell::Black),
        ];
        let b = board_with(&cells);
        assert_eq!(b.black_forbidden(7, 7), Some("四四禁手"));
    }

    #[test]
    fn straight_open_four_counts_once() {
        // .BBBB. 直四：只算 1 个四，且为活四
        let line: [u8; 11] = [2, 0, 1, 1, 1, 1, 0, 2, 2, 2, 2];
        let d = dir_shape(&line);
        assert_eq!(d.fours, 1);
        assert!(d.open_four);
    }

    #[test]
    fn broken_four_detected() {
        // BBB.B 断四：能补成五，算四
        let line: [u8; 11] = [2, 2, 0, 1, 1, 1, 0, 1, 0, 2, 2];
        let d = dir_shape(&line);
        assert!(d.fours >= 1);
    }

    #[test]
    fn open_three_detected() {
        let line: [u8; 11] = [2, 0, 0, 1, 1, 1, 0, 0, 0, 2, 2];
        assert!(is_open_three_line(&line));
    }

    #[test]
    fn closed_three_not_open() {
        let line: [u8; 11] = [2, 2, 2, 1, 1, 1, 0, 2, 2, 2, 2];
        assert!(!is_open_three_line(&line));
    }

    #[test]
    fn ai_blocks_opponent_four() {
        let cells: Vec<_> = (4..8).map(|c| (7, c, Cell::White)).collect();
        let b = board_with(&cells);
        let mut ai = Ai::new();
        let mv = ai
            .best_move(&b, Cell::Black, Cell::White, Difficulty::Hard, false)
            .expect("AI 应给出落子");
        assert!(mv == (7, 3) || mv == (7, 8), "没堵住白棋四连，走了 {:?}", mv);
    }

    #[test]
    fn ai_takes_win_over_block() {
        let mut cells: Vec<_> = (4..8).map(|c| (7, c, Cell::Black)).collect();
        cells.extend((0..4).map(|c| (0, c, Cell::White)));
        let b = board_with(&cells);
        let mut ai = Ai::new();
        let mv = ai
            .best_move(&b, Cell::Black, Cell::White, Difficulty::Hard, false)
            .expect("AI 应给出落子");
        assert!(mv == (7, 3) || mv == (7, 8), "未优先完成五连，走了 {:?}", mv);
    }

    #[test]
    fn ai_extends_open_three_to_open_four() {
        let cells = [
            (7, 5, Cell::Black),
            (7, 6, Cell::Black),
            (7, 7, Cell::Black),
        ];
        let b = board_with(&cells);
        let mut ai = Ai::new();
        let mv = ai
            .best_move(&b, Cell::Black, Cell::White, Difficulty::Hard, false)
            .expect("AI 应给出落子");
        assert!(
            mv == (7, 4) || mv == (7, 8),
            "AI 应把活三做成活四，实际走了 {:?}",
            mv
        );
    }

    #[test]
    fn empty_board_ai_plays_center() {
        let b = Board::new();
        let mut ai = Ai::new();
        let mv = ai
            .best_move(&b, Cell::Black, Cell::White, Difficulty::Hard, false)
            .unwrap();
        assert_eq!(mv, (BOARD_SIZE / 2, BOARD_SIZE / 2));
    }

    #[test]
    fn black_ai_avoids_forbidden() {
        let cells = [
            (7, 5, Cell::Black),
            (7, 6, Cell::Black),
            (5, 7, Cell::Black),
            (6, 7, Cell::Black),
        ];
        let b = board_with(&cells);
        let mut ai = Ai::new();
        let mv = ai
            .best_move(&b, Cell::Black, Cell::White, Difficulty::Hard, true)
            .expect("AI 应给出落子");
        assert_ne!(mv, (7, 7), "黑棋 AI 选了禁手点 (7,7)");
        assert!(b.black_forbidden(mv.0, mv.1).is_none(), "AI 落子触犯禁手");
    }

    #[test]
    fn cjk_font_loads_and_parses() {
        // 若系统有中文字体，必须能被 ab_glyph 解析（覆盖 .ttc 等情况）
        if let Some(bytes) = load_cjk_font() {
            assert!(font_ok(&bytes), "加载到的字体无法被 ab_glyph 解析");
        }
    }

    #[test]
    fn vcf_finds_forced_win() {
        // 白棋活三，VCF 应能找到做活四的必胜手
        let cells = [
            (7, 5, Cell::White),
            (7, 6, Cell::White),
            (7, 7, Cell::White),
        ];
        let mut b = board_with(&cells);
        let mut budget = Budget::new(1000);
        let mv = vcf_win(&mut b, Cell::White, Cell::Black, 12, false, &mut budget);
        assert!(
            matches!(mv, Some((7, 4)) | Some((7, 8))),
            "VCF 未找到活四必胜，得到 {:?}",
            mv
        );
    }

    #[test]
    fn vcf_no_false_win() {
        let cells = [(7, 7, Cell::White)];
        let mut b = board_with(&cells);
        let mut budget = Budget::new(300);
        assert!(vcf_win(&mut b, Cell::White, Cell::Black, 6, false, &mut budget).is_none());
    }

    #[test]
    fn hard_ai_makes_open_four_via_vcf() {
        let cells = [
            (7, 5, Cell::White),
            (7, 6, Cell::White),
            (7, 7, Cell::White),
        ];
        let b = board_with(&cells);
        let mut ai = Ai::new();
        let mv = ai
            .best_move(&b, Cell::White, Cell::Black, Difficulty::Hard, false)
            .unwrap();
        assert!(
            matches!(mv, (7, 4) | (7, 8)),
            "困难 AI 应通过 VCF 做活四，得到 {:?}",
            mv
        );
    }

    #[test]
    fn engine_finds_winning_move() {
        let cells: Vec<_> = (4..8).map(|c| (7, c, Cell::White)).collect();
        let mut b = board_with(&cells);
        let deadline = Instant::now() + Duration::from_millis(300);
        let mut eng = Engine::new(false, 4, deadline);
        let mv = eng.search_root(&mut b, Cell::White).expect("应有落子");
        assert!(mv == (7, 3) || mv == (7, 8), "引擎未找到成五点: {:?}", mv);
    }

    #[test]
    fn engine_returns_legal_move() {
        let cells = [(7, 7, Cell::Black), (7, 8, Cell::White)];
        let mut b = board_with(&cells);
        let deadline = Instant::now() + Duration::from_millis(300);
        let mut eng = Engine::new(false, 3, deadline);
        let mv = eng.search_root(&mut b, Cell::Black).expect("应有落子");
        assert!(b.in_bounds(mv.0, mv.1) && b.grid[mv.0][mv.1] == Cell::Empty);
    }

    #[test]
    fn vct_finds_open_four_win() {
        let cells = [
            (7, 5, Cell::White),
            (7, 6, Cell::White),
            (7, 7, Cell::White),
        ];
        let mut b = board_with(&cells);
        let mut budget = Budget::new(1000);
        let mv = vct_win(&mut b, Cell::White, Cell::Black, 10, false, &mut budget);
        assert!(
            matches!(mv, Some((7, 4)) | Some((7, 8))),
            "VCT 应找到活四必胜，得到 {:?}",
            mv
        );
    }

    #[test]
    fn vct_rejects_lone_three_build() {
        // 仅有二连，做出活三后对手可堵，不应判为必胜
        let cells = [(7, 6, Cell::White), (7, 7, Cell::White)];
        let mut b = board_with(&cells);
        let mut budget = Budget::new(1000);
        assert!(vct_win(&mut b, Cell::White, Cell::Black, 8, false, &mut budget).is_none());
    }

    #[test]
    fn vct_finds_double_three_win() {
        // 双活三点 (7,7)：对手只能堵一路，另一路成活四取胜
        let cells = [
            (7, 5, Cell::White),
            (7, 6, Cell::White),
            (5, 7, Cell::White),
            (6, 7, Cell::White),
        ];
        let mut b = board_with(&cells);
        let mut budget = Budget::new(2000);
        let mv = vct_win(&mut b, Cell::White, Cell::Black, 10, false, &mut budget);
        assert_eq!(mv, Some((7, 7)), "VCT 应找到双活三必胜点，得到 {:?}", mv);
    }

    #[test]
    fn hard_ai_finds_double_three_via_vct() {
        let cells = [
            (7, 5, Cell::White),
            (7, 6, Cell::White),
            (5, 7, Cell::White),
            (6, 7, Cell::White),
        ];
        let b = board_with(&cells);
        let mut ai = Ai::new();
        let mv = ai
            .best_move(&b, Cell::White, Cell::Black, Difficulty::Hard, false)
            .unwrap();
        assert_eq!(mv, (7, 7), "困难 AI 应通过 VCT 走出双活三，得到 {:?}", mv);
    }

    #[test]
    fn undo_restores_cell() {
        let mut b = Board::new();
        b.place(7, 7, Cell::Black);
        assert_eq!(b.grid[7][7], Cell::Black);
        assert_eq!(b.undo(), Some((7, 7, Cell::Black)));
        assert_eq!(b.grid[7][7], Cell::Empty);
        assert!(b.history.is_empty());
    }
}
