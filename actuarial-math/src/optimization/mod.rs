//! Pure-Rust numerical optimization primitives.
//!
//! Currently provides a dense strictly convex Quadratic Programming (QP) solver
//! ([`qp`]) based on the Goldfarb-Idnani (1983) dual active-set method for
//! multi-tenor ALM KRD reinvestment optimization (`spec/krd-reinvestment-optimizer`).

pub mod qp;

pub use qp::{QpError, QpOptions, QpProblem, QpSolution, solve_convex_qp};
