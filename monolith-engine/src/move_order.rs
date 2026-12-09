//! Preallocated move ordering tables (TT, SEE captures, killers, countermoves, history, conthist, LMR).

use monolith_core::types::{Color, Move, MoveList, PieceType};
use monolith_core::Board;

use crate::eval::{see_ge, MG_PIECE_VALUES};
use crate::search_types::{apply_history_delta, captured_piece_value, MAX_PLY};

const PIECE_TO_SLOTS: usize = 12 * 64;
const CORR_SIZE: usize = 16_384;
const CORR_MASK: usize = CORR_SIZE - 1;
const CORR_SCALE: i32 = 256;
const CORR_MAX: i32 = 16_384; // +/- 64 cp max correction

#[inline]
fn pawn_corr_index(board: &Board) -> usize {
    let wp = board.piece_bb(Color::White, PieceType::Pawn);
    let bp = board.piece_bb(Color::Black, PieceType::Pawn);
    let mut h = wp.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ bp.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    h ^= h >> 30;
    h = h.wrapping_mul(0x94D0_49BB_1331_11EB);
    ((h ^ (h >> 27)) as usize) & CORR_MASK
}

#[inline]
fn capthist_indices(board: &Board, mv: Move) -> Option<(usize, usize, usize)> {
    let attacker = piece_to_slot(board, mv)? / 64;
    let to_sq = mv.to_sq().index();
    let victim_pt = if mv.is_en_passant() {
        PieceType::Pawn.index()
    } else if let Some((_, pt)) = board.piece_on(mv.to_sq()) {
        pt.index()
    } else {
        PieceType::Pawn.index()
    };
    Some((attacker, to_sq, victim_pt))
}

/// Maps a move on the pre-move `board` to its `(color, piece_type, to_sq)` slot in `0..768`.
#[inline]
pub(crate) fn piece_to_slot(board: &Board, mv: Move) -> Option<usize> {
    let (color, pt) = board.piece_on(mv.from_sq())?;
    Some(color.index() * 384 + pt.index() * 64 + mv.to_sq().index())
}

#[inline]
fn apply_conthist_delta(entry: &mut i16, delta: i32) {
    let mut val = *entry as i32;
    apply_history_delta(&mut val, delta);
    *entry = val.clamp(i16::MIN as i32 + 1, i16::MAX as i32 - 1) as i16;
}

/// Fixed-capacity move ordering state owned by [`crate::search::Searcher`].
pub(crate) struct OrderTables {
    pub killers: Vec<[Move; 2]>,
    pub history: Box<[[[i32; 64]; 64]; 2]>,
    pub conthist: Box<[[i16; PIECE_TO_SLOTS]; PIECE_TO_SLOTS]>,
    pub capthist: Box<[[[i16; 6]; 64]; 12]>,
    pub corrhist: Box<[[i16; CORR_SIZE]; 2]>,
    pub countermoves: Box<[[Move; 64]; 64]>,
    pub lmr_table: [[u8; 64]; 64],
}

impl OrderTables {
    pub fn new() -> Self {
        let mut lmr_table = [[0u8; 64]; 64];
        for (d, row) in lmr_table.iter_mut().enumerate().skip(1) {
            for (m, cell) in row.iter_mut().enumerate().skip(1) {
                let r = 0.65 + (d as f64).ln() * (m as f64).ln() / 2.10;
                *cell = (r.max(0.0) as u8).min(63);
            }
        }

        let ch_vec = vec![[0i16; PIECE_TO_SLOTS]; PIECE_TO_SLOTS];
        let conthist: Box<[[i16; PIECE_TO_SLOTS]; PIECE_TO_SLOTS]> = ch_vec
            .into_boxed_slice()
            .try_into()
            .unwrap_or_else(|_| unreachable!("conthist len == PIECE_TO_SLOTS"));

        let corr_vec = vec![[0i16; CORR_SIZE]; 2];
        let corrhist: Box<[[i16; CORR_SIZE]; 2]> = corr_vec
            .into_boxed_slice()
            .try_into()
            .unwrap_or_else(|_| unreachable!("corrhist len == 2"));

        Self {
            killers: vec![[Move::NONE; 2]; MAX_PLY],
            history: Box::new([[[0i32; 64]; 64]; 2]),
            conthist,
            capthist: Box::new([[[0i16; 6]; 64]; 12]),
            corrhist,
            countermoves: Box::new([[Move::NONE; 64]; 64]),
            lmr_table,
        }
    }

    pub fn clear(&mut self) {
        self.killers.fill([Move::NONE; 2]);
        for side in self.history.iter_mut() {
            for from in side.iter_mut() {
                from.fill(0);
            }
        }
        for row in self.conthist.iter_mut() {
            row.fill(0);
        }
        for piece in self.capthist.iter_mut() {
            for sq in piece.iter_mut() {
                sq.fill(0);
            }
        }
        for side in self.corrhist.iter_mut() {
            side.fill(0);
        }
        for row in self.countermoves.iter_mut() {
            row.fill(Move::NONE);
        }
    }

    pub fn age_for_search(&mut self) {
        for side in self.history.iter_mut() {
            for from in side.iter_mut() {
                for val in from.iter_mut() {
                    *val /= 2;
                }
            }
        }
        for row in self.conthist.iter_mut() {
            for val in row.iter_mut() {
                *val /= 2;
            }
        }
        for piece in self.capthist.iter_mut() {
            for sq in piece.iter_mut() {
                for val in sq.iter_mut() {
                    *val /= 2;
                }
            }
        }
        self.killers.fill([Move::NONE; 2]);
    }

    #[inline]
    pub fn corr_adjustment(&self, board: &Board) -> i32 {
        let stm = board.side_to_move().index();
        let idx = pawn_corr_index(board);
        (self.corrhist[stm][idx] as i32) / CORR_SCALE
    }

    #[inline]
    pub fn update_corr(&mut self, board: &Board, depth: u8, diff: i32) {
        let stm = board.side_to_move().index();
        let idx = pawn_corr_index(board);
        let weight = (depth as i32 + 1).min(16);
        let scaled_diff = (diff * CORR_SCALE).clamp(-CORR_MAX, CORR_MAX);
        let entry = &mut self.corrhist[stm][idx];
        let cur = *entry as i32;
        let updated = (cur * (256 - weight) + scaled_diff * weight) / 256;
        *entry = updated.clamp(-CORR_MAX, CORR_MAX) as i16;
    }

    #[inline]
    pub fn store_killer(&mut self, ply: usize, mv: Move) {
        if self.killers[ply][0] != mv {
            self.killers[ply][1] = self.killers[ply][0];
            self.killers[ply][0] = mv;
        }
    }

    #[inline]
    pub fn store_countermove(&mut self, prev_move: Move, mv: Move) {
        if !prev_move.is_none() {
            self.countermoves[prev_move.from_sq().index()][prev_move.to_sq().index()] = mv;
        }
    }

    #[inline]
    pub fn countermove_for(&self, prev_move: Move) -> Move {
        if prev_move.is_none() {
            Move::NONE
        } else {
            self.countermoves[prev_move.from_sq().index()][prev_move.to_sq().index()]
        }
    }

    #[inline]
    pub fn quiet_score(
        &self,
        board: &Board,
        stm_idx: usize,
        mv: Move,
        ch1: Option<usize>,
        ch2: Option<usize>,
    ) -> i32 {
        let mut sc = self.history[stm_idx][mv.from_sq().index()][mv.to_sq().index()];
        if let Some(slot) = piece_to_slot(board, mv) {
            if let Some(p1) = ch1 {
                sc += self.conthist[p1][slot] as i32;
            }
            if let Some(p2) = ch2 {
                sc += self.conthist[p2][slot] as i32;
            }
        }
        sc
    }

    pub fn update_history(
        &mut self,
        board: &Board,
        best: Move,
        depth: u8,
        quiet_tried: &MoveList,
        ch1: Option<usize>,
        ch2: Option<usize>,
    ) {
        let bonus = (depth as i32) * (depth as i32);
        let stm_idx = board.side_to_move().index();
        {
            let side = &mut self.history[stm_idx];
            apply_history_delta(
                &mut side[best.from_sq().index()][best.to_sq().index()],
                bonus,
            );
            for &q in quiet_tried.iter() {
                apply_history_delta(&mut side[q.from_sq().index()][q.to_sq().index()], -bonus);
            }
        }

        if ch1.is_some() || ch2.is_some() {
            if let Some(best_slot) = piece_to_slot(board, best) {
                if let Some(p1) = ch1 {
                    apply_conthist_delta(&mut self.conthist[p1][best_slot], bonus);
                }
                if let Some(p2) = ch2 {
                    apply_conthist_delta(&mut self.conthist[p2][best_slot], bonus);
                }
            }
            for &q in quiet_tried.iter() {
                if let Some(q_slot) = piece_to_slot(board, q) {
                    if let Some(p1) = ch1 {
                        apply_conthist_delta(&mut self.conthist[p1][q_slot], -bonus);
                    }
                    if let Some(p2) = ch2 {
                        apply_conthist_delta(&mut self.conthist[p2][q_slot], -bonus);
                    }
                }
            }
        }
    }

    pub fn update_capthist(
        &mut self,
        board: &Board,
        best: Move,
        depth: u8,
        noisy_tried: &MoveList,
    ) {
        let bonus = (depth as i32) * (depth as i32);
        if let Some((a, to, v)) = capthist_indices(board, best) {
            apply_conthist_delta(&mut self.capthist[a][to][v], bonus);
        }
        for &m in noisy_tried.iter() {
            if let Some((a, to, v)) = capthist_indices(board, m) {
                apply_conthist_delta(&mut self.capthist[a][to][v], -bonus);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn score_moves(
        &self,
        board: &Board,
        list: &MoveList,
        scores: &mut [i32; MoveList::CAPACITY],
        tt_move: Move,
        ply: usize,
        prev_move: Move,
        ch1: Option<usize>,
        ch2: Option<usize>,
    ) {
        let stm_idx = board.side_to_move().index();
        let k0 = self.killers[ply][0];
        let k1 = self.killers[ply][1];
        let cm = self.countermove_for(prev_move);

        for (i, &mv) in list.iter().enumerate() {
            if mv == tt_move {
                scores[i] = 2_000_000;
                continue;
            }

            if mv.is_capture() || mv.is_promotion() {
                let victim_val = if mv.is_capture() {
                    captured_piece_value(board, mv)
                } else {
                    0
                };
                let attacker_val = board
                    .piece_on(mv.from_sq())
                    .map(|(_, pt)| MG_PIECE_VALUES[pt.index()])
                    .unwrap_or(100);
                let promo_val = mv
                    .promotion_piece()
                    .map(|pt| MG_PIECE_VALUES[pt.index()])
                    .unwrap_or(0);
                let ch_score = capthist_indices(board, mv)
                    .map(|(a, to, v)| self.capthist[a][to][v] as i32)
                    .unwrap_or(0);
                let mvv_lva = victim_val * 16 - attacker_val + promo_val + ch_score / 4;
                if see_ge(board, mv, 0) {
                    scores[i] = 1_000_000 + mvv_lva;
                } else {
                    scores[i] = -50_000 + mvv_lva;
                }
            } else if mv == k0 {
                scores[i] = 900_000;
            } else if mv == k1 {
                scores[i] = 800_000;
            } else if mv == cm {
                scores[i] = 750_000;
            } else {
                scores[i] = self.quiet_score(board, stm_idx, mv, ch1, ch2);
            }
        }
    }
}
