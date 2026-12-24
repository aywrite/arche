// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2022-2026 Andrew Wright

pub mod bench;
mod bitboard;
mod board;
pub mod census;
pub mod effort;
mod engine;
mod eval;
pub mod extension;
pub mod forced;
mod ghi;
mod late_move;
mod limits;
mod magic;
mod misc;
mod ordering;
mod play;
mod psqt;
pub mod recorder;
pub mod reduction;
pub mod residual;
pub mod strategy;
mod swap_table;
pub mod tactics;
mod transposition;
pub mod tune;
mod value;
mod zobrist;

pub use board::{Board, Unplayable};
pub use engine::{
    Ablation, AlphaBeta, Engine, MAX_PLY, PvLine, ScoreBound, SearchConfig, SearchOutcome,
    SearchParameters, SearchResult,
};
pub use limits::{Clock, Limits, RootNodes};
pub use misc::{Color, Score};
pub use play::Play;
pub use transposition::DEFAULT_TABLE_BYTES;

/// The starting position.
pub const STARTING_FEN: &str = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";
