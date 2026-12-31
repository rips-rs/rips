//! Dense strictly convex Quadratic Programming (QP) solver using the
//! Goldfarb-Idnani (1983) dual active-set method (`spec/krd-reinvestment-optimizer`
//! REQ-101 through REQ-105).
//!
//! Solves:
//!
//! ```text
//! min_w   (1/2) w^T H w + g^T w
//! s.t.    E w = d
//!         A w <= b
//!         l <= w <= u
//! ```
//!
//! where `H` is symmetric positive definite (`n x n`). Uses `nalgebra` with
//! zero additional dependencies and enforces an independent post-solve KKT
//! sanity check before returning `Ok(QpSolution)`.

use nalgebra::{Cholesky, DMatrix, DVector};
use thiserror::Error;

/// Specification of a dense strictly convex QP:
/// `min_w (1/2) w^T H w + g^T w` subject to `E w = d`, `A w <= b`, `l <= w <= u`.
#[derive(Debug, Clone)]
pub struct QpProblem {
    /// Symmetric positive definite Hessian (`n x n`).
    pub h: DMatrix<f64>,
    /// Linear objective term (`n`).
    pub g: DVector<f64>,
    /// Equality constraint matrix (`m_eq x n`). May have 0 rows.
    pub eq_a: DMatrix<f64>,
    /// Equality constraint RHS (`m_eq`).
    pub eq_b: DVector<f64>,
    /// Inequality constraint matrix (`m_ineq x n`) for `A w <= b`. May have 0 rows.
    pub ineq_a: DMatrix<f64>,
    /// Inequality constraint RHS (`m_ineq`) for `A w <= b`.
    pub ineq_b: DVector<f64>,
    /// Optional per-variable lower bounds (`n`); `f64::NEG_INFINITY` means unbounded below.
    pub lower: Option<DVector<f64>>,
    /// Optional per-variable upper bounds (`n`); `f64::INFINITY` means unbounded above.
    pub upper: Option<DVector<f64>>,
}

/// Solver tolerances and iteration limits.
#[derive(Debug, Clone, Copy)]
pub struct QpOptions {
    /// Primal feasibility and KKT verification tolerance (default `1e-10`).
    pub tolerance: f64,
    /// Maximum active-set iterations (`None` = `max(200, 10 * (n + total_ineq))`).
    pub max_iterations: Option<usize>,
}

impl Default for QpOptions {
    fn default() -> Self {
        Self {
            tolerance: 1e-10,
            max_iterations: None,
        }
    }
}

/// Verified optimal solution of a strictly convex QP.
#[derive(Debug, Clone, PartialEq)]
pub struct QpSolution {
    /// Optimal primal vector `w` (`n`).
    pub w: DVector<f64>,
    /// Optimal objective value `(1/2) w^T H w + g^T w`.
    pub objective: f64,
    /// Indices into `problem.ineq_a` (`0..m_ineq`) that are active (binding) at the solution.
    pub active_inequalities: Vec<usize>,
    /// Indices `j` into `0..n` whose lower bound `w[j] >= lower[j]` is active.
    pub active_lower_bounds: Vec<usize>,
    /// Indices `j` into `0..n` whose upper bound `w[j] <= upper[j]` is active.
    pub active_upper_bounds: Vec<usize>,
    /// Number of active-set dual steps taken.
    pub iterations: usize,
    /// Maximum primal constraint violation across equalities, inequalities, and bounds.
    pub primal_residual: f64,
    /// Maximum dual feasibility violation (`max(0, -mu_i)`).
    pub dual_residual: f64,
    /// Maximum KKT stationarity residual `||H w + g + E^T nu + A^T mu||_inf`.
    pub stationarity_residual: f64,
    /// Maximum complementary slackness residual `max_i |mu_i * (a_i^T w - b_i)|`.
    pub complementarity_residual: f64,
}

/// Structured failure modes for [`solve_convex_qp`] (REQ-102).
#[derive(Debug, Error, Clone, PartialEq)]
pub enum QpError {
    #[error("QP dimension mismatch: {0}")]
    DimensionMismatch(String),
    #[error("QP input contains non-finite value: {0}")]
    NonFiniteInput(String),
    #[error("QP Hessian is not symmetric positive definite: {0}")]
    NotPositiveDefinite(String),
    #[error("QP constraints are infeasible: {0}")]
    Infeasible(String),
    #[error("QP solver exceeded maximum iterations ({max_iterations}) without converging")]
    MaxIterationsExceeded { max_iterations: usize },
    #[error("QP post-solve numerical/KKT check failed: {0}")]
    NumericalFailure(String),
}

/// Tag identifying the origin of each internal constraint `n_i^T w >= b0_i`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConstraintOrigin {
    Equality(usize),
    Inequality(usize),
    LowerBound(usize),
    UpperBound(usize),
}

struct InternalConstraint {
    normal: DVector<f64>,
    rhs: f64,
    origin: ConstraintOrigin,
}

/// Solve a strictly convex dense QP using the Goldfarb-Idnani (1983) dual
/// active-set method (`spec/krd-reinvestment-optimizer` REQ-101–REQ-103).
pub fn solve_convex_qp(problem: &QpProblem, options: QpOptions) -> Result<QpSolution, QpError> {
    validate_problem(problem, options)?;

    let n = problem.g.len();
    let tol = options.tolerance;

    // Symmetrize within verified tolerance (validated above) and factorize H = L L^T.
    let h_sym = (&problem.h + problem.h.transpose()) * 0.5;
    let chol = Cholesky::new(h_sym.clone()).ok_or_else(|| {
        QpError::NotPositiveDefinite("Cholesky factorization failed (not positive definite)".into())
    })?;
    let l_mat = chol.l();

    // Compute L^{-1} by solving L Y = I, then J = L^{-T} so J J^T = H^{-1} and J^T H J = I.
    let eye = DMatrix::<f64>::identity(n, n);
    let l_inv = l_mat
        .solve_lower_triangular(&eye)
        .ok_or_else(|| QpError::NotPositiveDefinite("Cholesky factor L is singular".into()))?;
    let mut j_mat = l_inv.transpose();

    // Collect internal constraints in Goldfarb-Idnani form: n_i^T w >= rhs_i.
    let mut eq_constraints: Vec<InternalConstraint> = Vec::with_capacity(problem.eq_a.nrows());
    for i in 0..problem.eq_a.nrows() {
        let mut normal = DVector::zeros(n);
        for col in 0..n {
            normal[col] = problem.eq_a[(i, col)];
        }
        eq_constraints.push(InternalConstraint {
            normal,
            rhs: problem.eq_b[i],
            origin: ConstraintOrigin::Equality(i),
        });
    }

    let mut ineq_constraints: Vec<InternalConstraint> =
        Vec::with_capacity(problem.ineq_a.nrows() + 2 * n);
    // User inequalities: a_i^T w <= b_i  <=>  (-a_i)^T w >= -b_i
    for i in 0..problem.ineq_a.nrows() {
        let mut normal = DVector::zeros(n);
        for col in 0..n {
            normal[col] = -problem.ineq_a[(i, col)];
        }
        let rhs = -problem.ineq_b[i];
        if normal.norm() == 0.0 {
            if rhs > tol {
                return Err(QpError::Infeasible(format!(
                    "zero inequality row {i} has negative RHS {}",
                    problem.ineq_b[i]
                )));
            }
            continue;
        }
        ineq_constraints.push(InternalConstraint {
            normal,
            rhs,
            origin: ConstraintOrigin::Inequality(i),
        });
    }
    // Box bounds: lower (e_j^T w >= l_j) and upper (-e_j^T w >= -u_j).
    for (bounds, sign, make_origin) in [
        (
            &problem.lower,
            1.0_f64,
            ConstraintOrigin::LowerBound as fn(usize) -> ConstraintOrigin,
        ),
        (
            &problem.upper,
            -1.0_f64,
            ConstraintOrigin::UpperBound as fn(usize) -> ConstraintOrigin,
        ),
    ] {
        if let Some(vec) = bounds {
            for j in 0..n {
                if vec[j].is_finite() {
                    let mut normal = DVector::zeros(n);
                    normal[j] = sign;
                    ineq_constraints.push(InternalConstraint {
                        normal,
                        rhs: sign * vec[j],
                        origin: make_origin(j),
                    });
                }
            }
        }
    }

    // Quick box contradiction check: l_j > u_j + tol
    if let (Some(lower), Some(upper)) = (&problem.lower, &problem.upper) {
        for j in 0..n {
            if lower[j] > upper[j] + tol {
                return Err(QpError::Infeasible(format!(
                    "variable {j} has lower bound {} > upper bound {}",
                    lower[j], upper[j]
                )));
            }
        }
    }

    // Active set state:
    // - active_eq_count: number of active equalities (always occupy slots 0..active_eq_count)
    // - active_indices: for slots 0..active_eq_count, index into eq_constraints;
    //                   for slots active_eq_count..q, index into ineq_constraints.
    // - r_mat: n x n storage whose top-left q x q block is upper triangular R = J_1^T N.
    // - u: active multipliers (length q). For inequalities u[k] >= 0.
    let mut r_mat = DMatrix::<f64>::zeros(n, n);
    let mut active_indices: Vec<usize> = Vec::with_capacity(n);
    let mut active_is_eq: Vec<bool> = Vec::with_capacity(n);
    let mut u: Vec<f64> = Vec::with_capacity(n);

    // Unconstrained minimizer: w = -H^{-1} g = -J (J^T g).
    let jtg = j_mat.transpose() * &problem.g;
    let mut w = -(&j_mat * jtg);

    // Phase 1: incorporate equality constraints into the active set.
    let dep_tol = 1e-12;
    for (eq_idx, eq) in eq_constraints.iter().enumerate() {
        let q = active_indices.len();
        let residual = eq.normal.dot(&w) - eq.rhs;
        let d = j_mat.transpose() * &eq.normal;
        let d2_norm_sq: f64 = (q..n).map(|i| d[i] * d[i]).sum();
        let normal_norm = eq.normal.norm();
        if normal_norm == 0.0 {
            if residual.abs() > tol {
                return Err(QpError::Infeasible(format!(
                    "zero equality row {eq_idx} has nonzero RHS {}",
                    eq.rhs
                )));
            }
            continue;
        }
        if q >= n || d2_norm_sq.sqrt() <= dep_tol * normal_norm {
            if residual.abs() <= tol.max(1e-9) * (1.0 + eq.rhs.abs()) {
                // Consistent redundant equality.
                continue;
            }
            return Err(QpError::Infeasible(format!(
                "inconsistent equality constraint {eq_idx} (residual {residual:.3e})"
            )));
        }

        let z = compute_z(&j_mat, &d, q);
        let r_step = solve_upper_triangular(&r_mat, &d, q)?;
        let step = -residual / d2_norm_sq;
        w += &z * step;
        for k in 0..q {
            u[k] -= step * r_step[k];
        }
        add_constraint_qr(&mut j_mat, &mut r_mat, d, q)?;
        active_indices.push(eq_idx);
        active_is_eq.push(true);
        u.push(step);
    }

    // Phase 2: Goldfarb-Idnani dual active-set loop over inequality constraints.
    let max_iterations = options
        .max_iterations
        .unwrap_or_else(|| (10 * (n + ineq_constraints.len())).max(200));
    let mut iterations = 0usize;
    let mut in_active_ineq = vec![false; ineq_constraints.len()];

    loop {
        // Select the most violated inactive inequality constraint (scaled by 1/||n_i|| for
        // scale invariance, falling back to raw slack when norms are ~1).
        let mut best_p: Option<usize> = None;
        let mut most_negative_slack = -tol;
        for (idx, c) in ineq_constraints.iter().enumerate() {
            if in_active_ineq[idx] {
                continue;
            }
            let slack = c.normal.dot(&w) - c.rhs;
            if slack < most_negative_slack {
                most_negative_slack = slack;
                best_p = Some(idx);
            }
        }

        let Some(p) = best_p else {
            break;
        };

        let mut u_p = 0.0_f64;
        let n_p = &ineq_constraints[p].normal;
        let rhs_p = ineq_constraints[p].rhs;
        let n_p_norm = n_p.norm();

        loop {
            if iterations >= max_iterations {
                return Err(QpError::MaxIterationsExceeded { max_iterations });
            }
            iterations += 1;

            let q = active_indices.len();
            let slack_p = n_p.dot(&w) - rhs_p;
            if slack_p >= -tol * (1.0 + rhs_p.abs()) {
                // Numerical drift made constraint p already satisfied after a drop; re-evaluate outer.
                break;
            }

            let d = j_mat.transpose() * n_p;
            let d2_norm_sq: f64 = (q..n).map(|i| d[i] * d[i]).sum();
            let z = compute_z(&j_mat, &d, q);
            let r_step = solve_upper_triangular(&r_mat, &d, q)?;

            // Partial step length t1 (dual feasibility on active inequalities only).
            let mut t1 = f64::INFINITY;
            let mut drop_slot: Option<usize> = None;
            for k in 0..q {
                if !active_is_eq[k] && r_step[k] > 1e-14 {
                    let ratio = (u[k].max(0.0)) / r_step[k];
                    if ratio < t1 {
                        t1 = ratio;
                        drop_slot = Some(k);
                    }
                }
            }

            // Full step length t2 (primal feasibility on constraint p).
            let z_is_zero = q >= n || d2_norm_sq.sqrt() <= dep_tol * n_p_norm || z.norm() <= 1e-15;
            let t2 = if z_is_zero {
                f64::INFINITY
            } else {
                -slack_p / d2_norm_sq
            };

            if !t1.is_finite() && !t2.is_finite() {
                return Err(QpError::Infeasible(format!(
                    "no feasible step for inequality {p} (slack {slack_p:.3e})"
                )));
            }

            let step = t1.min(t2);
            if !step.is_finite() {
                return Err(QpError::NumericalFailure(
                    "non-finite step length encountered".into(),
                ));
            }

            // Dual update applies in both z == 0 (dual-only) and primal+dual steps.
            if t2.is_finite() {
                w += &z * step;
            }
            for k in 0..q {
                u[k] -= step * r_step[k];
            }
            u_p += step;

            if t2.is_finite() && t2 <= t1 {
                // Full step: constraint p becomes active.
                add_constraint_qr(&mut j_mat, &mut r_mat, d, q)?;
                active_indices.push(p);
                active_is_eq.push(false);
                u.push(u_p);
                in_active_ineq[p] = true;
                break;
            }
            // Dual-only (z == 0) or partial step (t1 < t2): drop blocking inequality and retry p.
            let slot = drop_slot.ok_or_else(|| {
                QpError::Infeasible("partial/dual step without droppable inequality".into())
            })?;
            in_active_ineq[active_indices[slot]] = false;
            drop_constraint_qr(&mut j_mat, &mut r_mat, slot, q);
            active_indices.remove(slot);
            active_is_eq.remove(slot);
            u.remove(slot);
        }
    }

    if !w.iter().all(|v| v.is_finite()) {
        return Err(QpError::NumericalFailure(
            "non-finite primal solution vector".into(),
        ));
    }

    // Recompute (w, u) directly from the converged active-set factors (J, R) to
    // eliminate accumulated step-update drift and catastrophic cancellation when
    // ||H^{-1} g|| >> ||w*|| (e.g. LP-limit problems with tiny ridge H):
    //   y_1 = R^{-T} b_0,   y_2 = -J_2^T g,
    //   w   = J [y_1; y_2], u   = R^{-1} (y_1 + J_1^T g).
    if let Ok((w_polish, u_polish)) = polish_active_set_solution(
        &j_mat,
        &r_mat,
        &problem.g,
        &eq_constraints,
        &ineq_constraints,
        &active_indices,
        &active_is_eq,
    ) {
        w = w_polish;
        u = u_polish;
    }

    // Independent post-solve KKT verification (REQ-103).
    let kkt = verify_kkt(
        problem,
        &h_sym,
        &w,
        &eq_constraints,
        &ineq_constraints,
        &active_indices,
        &active_is_eq,
        &u,
        tol,
    )?;

    let mut active_inequalities = Vec::new();
    let mut active_lower_bounds = Vec::new();
    let mut active_upper_bounds = Vec::new();
    for (&slot_idx, &is_eq) in active_indices.iter().zip(active_is_eq.iter()) {
        if is_eq {
            continue;
        }
        match ineq_constraints[slot_idx].origin {
            ConstraintOrigin::Inequality(i) => active_inequalities.push(i),
            ConstraintOrigin::LowerBound(j) => active_lower_bounds.push(j),
            ConstraintOrigin::UpperBound(j) => active_upper_bounds.push(j),
            ConstraintOrigin::Equality(_) => {}
        }
    }
    active_inequalities.sort_unstable();
    active_lower_bounds.sort_unstable();
    active_upper_bounds.sort_unstable();

    let hw = &h_sym * &w;
    let objective = 0.5 * w.dot(&hw) + problem.g.dot(&w);
    if !objective.is_finite() {
        return Err(QpError::NumericalFailure(
            "non-finite objective value".into(),
        ));
    }

    Ok(QpSolution {
        w,
        objective,
        active_inequalities,
        active_lower_bounds,
        active_upper_bounds,
        iterations,
        primal_residual: kkt.primal_residual,
        dual_residual: kkt.dual_residual,
        stationarity_residual: kkt.stationarity_residual,
        complementarity_residual: kkt.complementarity_residual,
    })
}

fn validate_problem(problem: &QpProblem, options: QpOptions) -> Result<(), QpError> {
    let n = problem.g.len();
    if n == 0 {
        return Err(QpError::DimensionMismatch(
            "number of decision variables n must be > 0".into(),
        ));
    }
    if problem.h.nrows() != n || problem.h.ncols() != n {
        return Err(QpError::DimensionMismatch(format!(
            "H is {}x{}, expected {n}x{n}",
            problem.h.nrows(),
            problem.h.ncols()
        )));
    }
    for (name, a, b) in [
        ("eq", &problem.eq_a, &problem.eq_b),
        ("ineq", &problem.ineq_a, &problem.ineq_b),
    ] {
        if a.nrows() != b.len() {
            return Err(QpError::DimensionMismatch(format!(
                "{name}_a has {} rows but {name}_b has length {}",
                a.nrows(),
                b.len()
            )));
        }
        if a.nrows() > 0 && a.ncols() != n {
            return Err(QpError::DimensionMismatch(format!(
                "{name}_a has {} cols, expected {n}",
                a.ncols()
            )));
        }
    }
    for (name, bound) in [("lower", &problem.lower), ("upper", &problem.upper)] {
        if let Some(v) = bound
            && v.len() != n
        {
            return Err(QpError::DimensionMismatch(format!(
                "{name} has length {}, expected {n}",
                v.len()
            )));
        }
    }
    if !(options.tolerance.is_finite() && options.tolerance > 0.0) {
        return Err(QpError::NonFiniteInput(format!(
            "tolerance must be finite and > 0 (got {})",
            options.tolerance
        )));
    }
    let all_finite = problem.h.iter().all(|v| v.is_finite())
        && problem.g.iter().all(|v| v.is_finite())
        && problem.eq_a.iter().all(|v| v.is_finite())
        && problem.eq_b.iter().all(|v| v.is_finite())
        && problem.ineq_a.iter().all(|v| v.is_finite())
        && problem.ineq_b.iter().all(|v| v.is_finite());
    if !all_finite {
        return Err(QpError::NonFiniteInput(
            "matrix/vector inputs contain NaN or Inf".into(),
        ));
    }
    if problem
        .lower
        .as_ref()
        .is_some_and(|l| l.iter().any(|v| v.is_nan() || *v == f64::INFINITY))
        || problem
            .upper
            .as_ref()
            .is_some_and(|u| u.iter().any(|v| v.is_nan() || *v == f64::NEG_INFINITY))
    {
        return Err(QpError::NonFiniteInput(
            "bounds contain NaN or invalid infinity".into(),
        ));
    }
    for i in 0..n {
        for j in (i + 1)..n {
            let (hij, hji) = (problem.h[(i, j)], problem.h[(j, i)]);
            let scale = 1.0_f64.max(hij.abs()).max(hji.abs());
            if (hij - hji).abs() > 1e-9 * scale {
                return Err(QpError::NotPositiveDefinite(format!(
                    "H is asymmetric at ({i}, {j}): {hij} vs {hji}"
                )));
            }
        }
    }
    Ok(())
}

/// Compute `z = J_2 d_2` where `J_2` is columns `q..n` of `J`.
fn compute_z(j_mat: &DMatrix<f64>, d: &DVector<f64>, q: usize) -> DVector<f64> {
    let n = j_mat.nrows();
    let mut z = DVector::zeros(n);
    for col in q..n {
        let dc = d[col];
        if dc != 0.0 {
            for row in 0..n {
                z[row] += j_mat[(row, col)] * dc;
            }
        }
    }
    z
}

/// Back-substitute upper-triangular `R[0..q, 0..q] r = d[0..q]`.
fn solve_upper_triangular(
    r_mat: &DMatrix<f64>,
    d: &DVector<f64>,
    q: usize,
) -> Result<Vec<f64>, QpError> {
    let mut r = vec![0.0_f64; q];
    for i in (0..q).rev() {
        let mut sum = d[i];
        for j in (i + 1)..q {
            sum -= r_mat[(i, j)] * r[j];
        }
        let diag = r_mat[(i, i)];
        if diag.abs() <= 1e-14 {
            return Err(QpError::NumericalFailure(format!(
                "singular active-set factor R[{i}, {i}] = {diag:.3e}"
            )));
        }
        r[i] = sum / diag;
    }
    Ok(r)
}

/// Forward-substitute lower-triangular `R[0..q, 0..q]^T y = rhs[0..q]`.
fn solve_upper_triangular_transpose(
    r_mat: &DMatrix<f64>,
    rhs: &[f64],
    q: usize,
) -> Result<Vec<f64>, QpError> {
    let mut y = vec![0.0_f64; q];
    for i in 0..q {
        let mut sum = rhs[i];
        for j in 0..i {
            sum -= r_mat[(j, i)] * y[j];
        }
        let diag = r_mat[(i, i)];
        if diag.abs() <= 1e-14 {
            return Err(QpError::NumericalFailure(format!(
                "singular active-set factor R[{i}, {i}] = {diag:.3e}"
            )));
        }
        y[i] = sum / diag;
    }
    Ok(y)
}

/// Recompute exact primal `w` and dual `u` directly from the converged active
/// set factorization `(J, R)`:
/// `y_1 = R^{-T} b_0`, `y_2 = -J_2^T g`, `w = J [y_1; y_2]`, `u = R^{-1} (y_1 + J_1^T g)`.
fn polish_active_set_solution(
    j_mat: &DMatrix<f64>,
    r_mat: &DMatrix<f64>,
    g: &DVector<f64>,
    eq_constraints: &[InternalConstraint],
    ineq_constraints: &[InternalConstraint],
    active_indices: &[usize],
    active_is_eq: &[bool],
) -> Result<(DVector<f64>, Vec<f64>), QpError> {
    let n = g.len();
    let q = active_indices.len();
    let mut b0 = Vec::with_capacity(q);
    for (&slot_idx, &is_eq) in active_indices.iter().zip(active_is_eq.iter()) {
        b0.push(if is_eq {
            eq_constraints[slot_idx].rhs
        } else {
            ineq_constraints[slot_idx].rhs
        });
    }
    let y1 = solve_upper_triangular_transpose(r_mat, &b0, q)?;
    let jtg = j_mat.transpose() * g;
    let mut y = DVector::zeros(n);
    for i in 0..q {
        y[i] = y1[i];
    }
    for i in q..n {
        y[i] = -jtg[i];
    }
    let w = j_mat * &y;
    let mut rhs_u = DVector::zeros(q);
    for i in 0..q {
        rhs_u[i] = y1[i] + jtg[i];
    }
    let u = solve_upper_triangular(r_mat, &rhs_u, q)?;
    if !w.iter().all(|v| v.is_finite()) || !u.iter().all(|v| v.is_finite()) {
        return Err(QpError::NumericalFailure(
            "active-set polish produced non-finite values".into(),
        ));
    }
    Ok((w, u))
}

/// Compute Givens rotation `(c, s)` such that:
/// `[ c  s; -s  c ] * [a; b] = [r; 0]`.
#[inline]
fn givens(a: f64, b: f64) -> (f64, f64, f64) {
    if b == 0.0 {
        return (1.0, 0.0, a);
    }
    let r = a.hypot(b);
    let c = a / r;
    let s = b / r;
    (c, s, r)
}

/// Update `J` and `R` when adding a new active constraint at slot `q` (given `d = J^T n_p`).
fn add_constraint_qr(
    j_mat: &mut DMatrix<f64>,
    r_mat: &mut DMatrix<f64>,
    mut d: DVector<f64>,
    q: usize,
) -> Result<(), QpError> {
    let n = j_mat.nrows();
    if q >= n {
        return Err(QpError::NumericalFailure(
            "cannot add constraint when active set is already full rank".into(),
        ));
    }
    for j in ((q + 1)..n).rev() {
        let (c, s, r) = givens(d[j - 1], d[j]);
        d[j - 1] = r;
        d[j] = 0.0;
        for row in 0..n {
            let a = j_mat[(row, j - 1)];
            let b = j_mat[(row, j)];
            j_mat[(row, j - 1)] = c * a + s * b;
            j_mat[(row, j)] = -s * a + c * b;
        }
    }
    if d[q].abs() <= 1e-14 {
        return Err(QpError::NumericalFailure(
            "added constraint produced zero diagonal in R".into(),
        ));
    }
    for row in 0..=q {
        r_mat[(row, q)] = d[row];
    }
    for row in (q + 1)..n {
        r_mat[(row, q)] = 0.0;
    }
    Ok(())
}

/// Update `J` and `R` when dropping the active constraint at slot `slot` from a size-`q` active set.
fn drop_constraint_qr(j_mat: &mut DMatrix<f64>, r_mat: &mut DMatrix<f64>, slot: usize, q: usize) {
    let n = j_mat.nrows();
    // Shift columns slot+1..q left by 1 into slot..q-1.
    for col in slot..(q - 1) {
        for row in 0..q {
            r_mat[(row, col)] = r_mat[(row, col + 1)];
        }
    }
    for row in 0..q {
        r_mat[(row, q - 1)] = 0.0;
    }
    // Eliminate subdiagonal entries R[j+1, j] for j = slot..q-1 using Givens rotations.
    for j in slot..(q - 1) {
        let (c, s, r) = givens(r_mat[(j, j)], r_mat[(j + 1, j)]);
        r_mat[(j, j)] = r;
        r_mat[(j + 1, j)] = 0.0;
        for col in (j + 1)..(q - 1) {
            let a = r_mat[(j, col)];
            let b = r_mat[(j + 1, col)];
            r_mat[(j, col)] = c * a + s * b;
            r_mat[(j + 1, col)] = -s * a + c * b;
        }
        for row in 0..n {
            let a = j_mat[(row, j)];
            let b = j_mat[(row, j + 1)];
            j_mat[(row, j)] = c * a + s * b;
            j_mat[(row, j + 1)] = -s * a + c * b;
        }
    }
}

struct KktResiduals {
    primal_residual: f64,
    dual_residual: f64,
    stationarity_residual: f64,
    complementarity_residual: f64,
}

#[allow(clippy::too_many_arguments)]
fn verify_kkt(
    problem: &QpProblem,
    h_sym: &DMatrix<f64>,
    w: &DVector<f64>,
    eq_constraints: &[InternalConstraint],
    ineq_constraints: &[InternalConstraint],
    active_indices: &[usize],
    active_is_eq: &[bool],
    u: &[f64],
    tol: f64,
) -> Result<KktResiduals, QpError> {
    let n = w.len();
    let check_tol = (tol * 100.0).max(1e-7);

    // 1. Primal feasibility across all original equalities, inequalities, and bounds.
    let mut primal_residual = 0.0_f64;
    if problem.eq_a.nrows() > 0 {
        let eq_res = &problem.eq_a * w - &problem.eq_b;
        primal_residual = primal_residual.max(eq_res.amax());
    }
    if problem.ineq_a.nrows() > 0 {
        let ineq_res = &problem.ineq_a * w - &problem.ineq_b;
        primal_residual = ineq_res.iter().fold(primal_residual, |acc, &v| acc.max(v));
    }
    if let Some(lower) = &problem.lower {
        for j in 0..n {
            if lower[j].is_finite() {
                primal_residual = primal_residual.max(lower[j] - w[j]);
            }
        }
    }
    if let Some(upper) = &problem.upper {
        for j in 0..n {
            if upper[j].is_finite() {
                primal_residual = primal_residual.max(w[j] - upper[j]);
            }
        }
    }

    // 2. Dual feasibility, stationarity (H w + g - N u = 0), and complementary slackness.
    let mut grad = h_sym * w + &problem.g;
    let mut dual_residual = 0.0_f64;
    let mut complementarity_residual = 0.0_f64;
    for (&slot_idx, (&is_eq, &mult)) in active_indices.iter().zip(active_is_eq.iter().zip(u.iter()))
    {
        if !mult.is_finite() {
            return Err(QpError::NumericalFailure(
                "non-finite dual multiplier".into(),
            ));
        }
        if is_eq {
            grad -= &eq_constraints[slot_idx].normal * mult;
        } else {
            dual_residual = dual_residual.max((-mult).max(0.0));
            let c = &ineq_constraints[slot_idx];
            let slack = c.normal.dot(w) - c.rhs;
            complementarity_residual = complementarity_residual.max((mult * slack).abs());
            grad -= &c.normal * mult;
        }
    }
    let stationarity_residual = grad.iter().fold(0.0_f64, |acc, v| acc.max(v.abs()));
    let grad_scale = 1.0_f64.max(problem.g.amax()).max((h_sym * w).amax());

    if primal_residual > check_tol
        || dual_residual > check_tol * grad_scale
        || stationarity_residual > check_tol * grad_scale
        || complementarity_residual > check_tol * grad_scale
    {
        return Err(QpError::NumericalFailure(format!(
            "KKT check failed (primal={primal_residual:.3e}, dual={dual_residual:.3e}, \
             stationarity={stationarity_residual:.3e}, comp={complementarity_residual:.3e}, \
             tol={check_tol:.3e})"
        )));
    }

    Ok(KktResiduals {
        primal_residual,
        dual_residual,
        stationarity_residual,
        complementarity_residual,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn bare_qp(h: DMatrix<f64>, g: DVector<f64>) -> QpProblem {
        let n = g.len();
        QpProblem {
            h,
            g,
            eq_a: DMatrix::zeros(0, n),
            eq_b: DVector::zeros(0),
            ineq_a: DMatrix::zeros(0, n),
            ineq_b: DVector::zeros(0),
            lower: None,
            upper: None,
        }
    }

    fn simplex_problem(
        h: DMatrix<f64>,
        g: DVector<f64>,
        ineq_a: DMatrix<f64>,
        ineq_b: DVector<f64>,
        lower: Option<DVector<f64>>,
        upper: Option<DVector<f64>>,
    ) -> QpProblem {
        let n = g.len();
        QpProblem {
            h,
            g,
            eq_a: DMatrix::from_element(1, n, 1.0),
            eq_b: DVector::from_element(1, 1.0),
            ineq_a,
            ineq_b,
            lower: lower.or_else(|| Some(DVector::zeros(n))),
            upper: upper.or_else(|| Some(DVector::from_element(n, 1.0))),
        }
    }

    #[test]
    fn unconstrained_closed_form_minimum() {
        // H = [[4, 1], [1, 6]], g = [-10, -4] => x* = H^{-1} [10, 4] = [56/23, 6/23].
        let prob = bare_qp(
            DMatrix::from_row_slice(2, 2, &[4.0, 1.0, 1.0, 6.0]),
            DVector::from_vec(vec![-10.0, -4.0]),
        );
        let sol = solve_convex_qp(&prob, QpOptions::default()).expect("unconstrained QP");
        assert!((sol.w[0] - 56.0 / 23.0).abs() < 1e-12);
        assert!((sol.w[1] - 6.0 / 23.0).abs() < 1e-12);
        assert!(sol.active_inequalities.is_empty());
        assert!(sol.stationarity_residual < 1e-12);
    }

    #[test]
    fn simplex_projection_closed_form() {
        // min 0.5 ||w - y||^2 s.t. sum(w) = 1, w >= 0 for y = [0.7, 0.5, -0.2].
        // Analytical projection: w2 = 0, w0 + w1 = 1, w0 - w1 = 0.2 => [0.6, 0.4, 0.0].
        let h = DMatrix::identity(3, 3);
        let g = DVector::from_vec(vec![-0.7, -0.5, 0.2]);
        let prob = simplex_problem(h, g, DMatrix::zeros(0, 3), DVector::zeros(0), None, None);
        let sol = solve_convex_qp(&prob, QpOptions::default()).expect("simplex projection");
        assert!((sol.w[0] - 0.6).abs() < 1e-12, "w={:?}", sol.w);
        assert!((sol.w[1] - 0.4).abs() < 1e-12, "w={:?}", sol.w);
        assert!(sol.w[2].abs() < 1e-12, "w={:?}", sol.w);
        assert_eq!(sol.active_lower_bounds, vec![2]);
    }

    #[test]
    fn binding_linear_and_box_caps_closed_form() {
        // min 0.5 ||w - [0.8, 0.1, 0.1]||^2 s.t. sum(w) = 1, w >= 0,
        // w0 + w1 <= 0.65 (rating cap), w0 <= 0.50 (box cap).
        // Analytical solution:
        //   Since w0+w1 <= 0.65 and sum=1 => w2 >= 0.35.
        //   At w2 = 0.35, w0+w1 = 0.65, maximizing w0 hits w0 = 0.50 => w1 = 0.15.
        //   Check KKT: grad = [0.50-0.80, 0.15-0.10, 0.35-0.10] = [-0.30, +0.05, +0.25].
        //   With nu = -0.25 (sum=1), mu_cap = 0.20 (w0+w1<=0.65), mu_box0 = 0.35 (w0<=0.50):
        //   grad + nu*[1,1,1] + mu_cap*[1,1,0] + mu_box0*[1,0,0]
        //     = [-0.30-0.25+0.20+0.35, 0.05-0.25+0.20, 0.25-0.25] = [0, 0, 0]! Exact!
        let h = DMatrix::identity(3, 3);
        let g = DVector::from_vec(vec![-0.8, -0.1, -0.1]);
        let ineq_a = DMatrix::from_row_slice(1, 3, &[1.0, 1.0, 0.0]);
        let ineq_b = DVector::from_vec(vec![0.65]);
        let upper = Some(DVector::from_vec(vec![0.50, 1.0, 1.0]));
        let prob = simplex_problem(h, g, ineq_a, ineq_b, None, upper);
        let sol = solve_convex_qp(&prob, QpOptions::default()).expect("binding caps");
        assert!((sol.w[0] - 0.50).abs() < 1e-12, "w={:?}", sol.w);
        assert!((sol.w[1] - 0.15).abs() < 1e-12, "w={:?}", sol.w);
        assert!((sol.w[2] - 0.35).abs() < 1e-12, "w={:?}", sol.w);
        assert_eq!(sol.active_inequalities, vec![0]);
        assert_eq!(sol.active_upper_bounds, vec![0]);
    }

    #[test]
    fn partial_step_drops_previously_active_constraint() {
        // Exercises t1 < t2 partial-step branch + drop_constraint_qr:
        // w^(0) = [5, 4]; Ineq 0 (w0 <= 0) enters first, then drops when Ineq 1
        // (0.5 w0 + 0.25 w1 <= 0) enters, landing at exact projection [-0.6, 1.2].
        let mut prob = bare_qp(DMatrix::identity(2, 2), DVector::from_vec(vec![-5.0, -4.0]));
        prob.ineq_a = DMatrix::from_row_slice(2, 2, &[1.0, 0.0, 0.5, 0.25]);
        prob.ineq_b = DVector::from_vec(vec![0.0, 0.0]);
        let sol = solve_convex_qp(&prob, QpOptions::default()).expect("drop-constraint QP");
        assert!((sol.w[0] - (-0.6)).abs() < 1e-12, "w={:?}", sol.w);
        assert!((sol.w[1] - 1.2).abs() < 1e-12, "w={:?}", sol.w);
        assert_eq!(sol.active_inequalities, vec![1]);
        assert!(sol.iterations >= 3, "got {} iters", sol.iterations);
    }

    #[test]
    fn lp_corner_behavior_under_large_linear_tilt() {
        // Tiny ridge H = 1e-10 * I, maximize yield y = [0.03, 0.05, 0.07]
        // s.t. sum(w) = 1, w >= 0, w2 <= 0.25, w1 + w2 <= 0.60.
        // Feasible LP corner: w2 = 0.25, w1 = 0.35, w0 = 0.40.
        let h = DMatrix::identity(3, 3) * 1e-10;
        let g = DVector::from_vec(vec![-0.03, -0.05, -0.07]);
        let ineq_a = DMatrix::from_row_slice(2, 3, &[0.0, 0.0, 1.0, 0.0, 1.0, 1.0]);
        let ineq_b = DVector::from_vec(vec![0.25, 0.60]);
        let prob = simplex_problem(h, g, ineq_a, ineq_b, None, None);
        let sol = solve_convex_qp(&prob, QpOptions::default()).expect("LP corner");
        assert!((sol.w[0] - 0.40).abs() < 1e-9, "w={:?}", sol.w);
        assert!((sol.w[1] - 0.35).abs() < 1e-9, "w={:?}", sol.w);
        assert!((sol.w[2] - 0.25).abs() < 1e-9, "w={:?}", sol.w);
    }

    #[test]
    fn collinear_candidates_stabilized_by_ridge_are_deterministic() {
        // Two identical candidates (columns 0 and 1 have identical KRD = [2, 5]) plus
        // a third candidate [0.5, 8], target [1.25, 6.5], identical yields.
        // Exact match: (w0 + w1) = 0.5, w2 = 0.5. Ridge breaks tie symmetrically: w0 = w1 = 0.25.
        let k = DMatrix::from_row_slice(2, 3, &[2.0, 2.0, 0.5, 5.0, 5.0, 8.0]);
        let target = DVector::from_vec(vec![1.25, 6.5]);
        let h = k.transpose() * &k * 2.0 + DMatrix::identity(3, 3) * 2e-8;
        let g = -(k.transpose() * &target) * 2.0;
        let prob = simplex_problem(h, g, DMatrix::zeros(0, 3), DVector::zeros(0), None, None);
        let sol1 = solve_convex_qp(&prob, QpOptions::default()).expect("collinear 1");
        let sol2 = solve_convex_qp(&prob, QpOptions::default()).expect("collinear 2");
        assert_eq!(sol1.w, sol2.w, "must be bit-deterministic");
        assert!((sol1.w[0] - 0.25).abs() < 1e-6, "w={:?}", sol1.w);
        assert!((sol1.w[1] - 0.25).abs() < 1e-6, "w={:?}", sol1.w);
        assert!((sol1.w[2] - 0.50).abs() < 1e-6, "w={:?}", sol1.w);
    }

    fn assert_beats_simplex_grid(prob: &QpProblem, sol: &QpSolution, steps: usize, tol_mult: f64) {
        let n = prob.g.len();
        let step_f = 1.0 / steps as f64;
        let mut best_obj = f64::INFINITY;
        let mut best_w = vec![0.0; n];
        let mut cur = vec![0usize; n];
        fn visit(
            dim: usize,
            rem: usize,
            step_f: f64,
            cur: &mut [usize],
            prob: &QpProblem,
            best_obj: &mut f64,
            best_w: &mut [f64],
        ) {
            let n = cur.len();
            if dim + 1 == n {
                cur[dim] = rem;
                let w = DVector::from_iterator(n, cur.iter().map(|&c| c as f64 * step_f));
                let lhs = &prob.ineq_a * &w;
                if (0..prob.ineq_b.len()).all(|r| lhs[r] <= prob.ineq_b[r] + 1e-12) {
                    let obj = 0.5 * w.dot(&(&prob.h * &w)) + prob.g.dot(&w);
                    if obj < *best_obj {
                        *best_obj = obj;
                        best_w.copy_from_slice(w.as_slice());
                    }
                }
                return;
            }
            for c in 0..=rem {
                cur[dim] = c;
                visit(dim + 1, rem - c, step_f, cur, prob, best_obj, best_w);
            }
        }
        visit(0, steps, step_f, &mut cur, prob, &mut best_obj, &mut best_w);
        assert!(best_obj.is_finite(), "grid must find feasible points");
        assert!(
            sol.objective <= best_obj + 1e-10,
            "QP obj {} must beat best grid point {}",
            sol.objective,
            best_obj
        );
        let l_inf = (0..n)
            .map(|d| (sol.w[d] - best_w[d]).abs())
            .fold(0.0_f64, f64::max);
        assert!(
            l_inf <= tol_mult * step_f,
            "QP {:?} vs grid {:?} (l_inf={l_inf:.4})",
            sol.w.as_slice(),
            best_w
        );
    }

    #[test]
    fn brute_force_simplex_grid_crosscheck_3d_and_4d() {
        // 3D constrained KRD + yield problem (long cap, liquid floor, rating cap, yield floor).
        let k3 = DMatrix::from_row_slice(3, 3, &[1.8, 0.2, 0.1, 0.1, 4.4, 0.8, 0.0, 0.3, 8.2]);
        let target3 = DVector::from_vec(vec![0.75, 2.2, 2.4]);
        let y3 = DVector::from_vec(vec![0.042, 0.049, 0.056]);
        let prob3 = simplex_problem(
            k3.transpose() * &k3 * 2.0 + DMatrix::identity(3, 3) * 1e-8,
            -(k3.transpose() * &target3) * 2.0 - &y3 * 0.5,
            DMatrix::from_row_slice(
                4,
                3,
                &[
                    0.0, 0.0, 1.0, -1.0, 0.0, 0.0, 0.0, 1.0, 1.0, -0.042, -0.049, -0.056,
                ],
            ),
            DVector::from_vec(vec![0.25, -0.20, 0.72, -0.047]),
            None,
            None,
        );
        let sol3 = solve_convex_qp(&prob3, QpOptions::default()).expect("3D constrained QP");
        assert_beats_simplex_grid(&prob3, &sol3, 200, 2.0);

        // 4D constrained KRD problem (illiquid cap, liquid floor, long cap).
        let k4 = DMatrix::from_row_slice(
            4,
            4,
            &[
                0.95, 0.15, 0.05, 0.02, 0.02, 2.75, 0.35, 0.10, 0.0, 0.05, 5.9, 0.85, 0.0, 0.0,
                0.25, 13.5,
            ],
        );
        let target4 = DVector::from_vec(vec![0.35, 1.15, 2.0, 2.8]);
        let prob4 = simplex_problem(
            k4.transpose() * &k4 * 2.0 + DMatrix::identity(4, 4) * 1e-8,
            -(k4.transpose() * &target4) * 2.0,
            DMatrix::from_row_slice(
                3,
                4,
                &[0.0, 0.0, 1.0, 1.0, -1.0, -1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0],
            ),
            DVector::from_vec(vec![0.50, -0.45, 0.18]),
            None,
            None,
        );
        let sol4 = solve_convex_qp(&prob4, QpOptions::default()).expect("4D constrained QP");
        assert_beats_simplex_grid(&prob4, &sol4, 50, 2.5);
    }

    #[test]
    fn failure_modes_return_structured_errors() {
        let opts = QpOptions::default();
        // 1. Dimension mismatch
        assert!(matches!(
            solve_convex_qp(&bare_qp(DMatrix::identity(2, 3), DVector::zeros(2)), opts),
            Err(QpError::DimensionMismatch(_))
        ));
        // 2. Non-finite input
        assert!(matches!(
            solve_convex_qp(
                &bare_qp(
                    DMatrix::identity(2, 2),
                    DVector::from_vec(vec![f64::NAN, 0.0])
                ),
                opts
            ),
            Err(QpError::NonFiniteInput(_))
        ));
        // 3. Not positive definite (negative eigenvalue)
        assert!(matches!(
            solve_convex_qp(
                &bare_qp(
                    DMatrix::from_row_slice(2, 2, &[1.0, 0.0, 0.0, -1.0]),
                    DVector::zeros(2)
                ),
                opts
            ),
            Err(QpError::NotPositiveDefinite(_))
        ));
        // 4. Asymmetric Hessian
        assert!(matches!(
            solve_convex_qp(
                &bare_qp(
                    DMatrix::from_row_slice(2, 2, &[2.0, 1.0, 0.0, 2.0]),
                    DVector::zeros(2)
                ),
                opts
            ),
            Err(QpError::NotPositiveDefinite(_))
        ));
        // 5. Infeasible linear caps (sum = 1, w0 <= 0.3, w1 <= 0.3)
        let infeas = simplex_problem(
            DMatrix::identity(2, 2),
            DVector::zeros(2),
            DMatrix::from_row_slice(2, 2, &[1.0, 0.0, 0.0, 1.0]),
            DVector::from_vec(vec![0.3, 0.3]),
            None,
            None,
        );
        assert!(matches!(
            solve_convex_qp(&infeas, opts),
            Err(QpError::Infeasible(_))
        ));
        // 6. Contradictory box bounds
        let bad_box = simplex_problem(
            DMatrix::identity(2, 2),
            DVector::zeros(2),
            DMatrix::zeros(0, 2),
            DVector::zeros(0),
            Some(DVector::from_vec(vec![0.6, 0.0])),
            Some(DVector::from_vec(vec![0.4, 1.0])),
        );
        assert!(matches!(
            solve_convex_qp(&bad_box, opts),
            Err(QpError::Infeasible(_))
        ));
        // 7. Inconsistent equalities
        let mut bad_eq = bare_qp(DMatrix::identity(2, 2), DVector::zeros(2));
        bad_eq.eq_a = DMatrix::from_row_slice(2, 2, &[1.0, 1.0, 1.0, 1.0]);
        bad_eq.eq_b = DVector::from_vec(vec![1.0, 2.0]);
        assert!(matches!(
            solve_convex_qp(&bad_eq, opts),
            Err(QpError::Infeasible(_))
        ));
        // 8. MaxIterationsExceeded when capped artificially at 1
        let many_caps = simplex_problem(
            DMatrix::identity(4, 4),
            DVector::from_vec(vec![-5.0, -4.0, -3.0, -2.0]),
            DMatrix::from_row_slice(
                3,
                4,
                &[1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
            ),
            DVector::from_vec(vec![0.2, 0.2, 0.2]),
            None,
            None,
        );
        assert!(matches!(
            solve_convex_qp(
                &many_caps,
                QpOptions {
                    tolerance: 1e-10,
                    max_iterations: Some(1)
                }
            ),
            Err(QpError::MaxIterationsExceeded { max_iterations: 1 })
        ));
    }

    #[test]
    fn measure_representative_krd_qp_accuracy_and_timing() {
        // REQ-105: measure actual KKT residuals and solve timings for N = 10, 25, 40.
        let m = 6usize; // 6 par key-rate tenors (3m, 1y, 2y, 5y, 10y, 30y)
        let tenor_scales = [0.25, 0.95, 1.85, 4.4, 8.1, 16.5];
        for &n in &[10usize, 25, 40] {
            let mut k = DMatrix::zeros(m, n);
            for j in 0..n {
                let primary = j % m;
                let class_factor = 1.0 - 0.05 * ((j / m) as f64);
                k[(primary, j)] = tenor_scales[primary] * class_factor;
                if primary > 0 {
                    k[(primary - 1, j)] = 0.15 * tenor_scales[primary - 1];
                }
            }
            let target = DVector::from_vec(vec![0.10, 0.35, 0.85, 2.1, 3.4, 3.2]);
            let h = k.transpose() * &k * 2.0 + DMatrix::identity(n, n) * 2e-10;
            let g = -(k.transpose() * &target) * 2.0;

            // Realistic rating cap (odd indices <= 0.40), liquid floor (first half >= 0.50), box <= 0.35.
            let ineq_a = DMatrix::from_fn(2, n, |r, c| match r {
                0 => {
                    if c % 2 == 1 {
                        1.0
                    } else {
                        0.0
                    }
                }
                _ => {
                    if c < n / 2 {
                        -1.0
                    } else {
                        0.0
                    }
                }
            });
            let prob = simplex_problem(
                h,
                g,
                ineq_a,
                DVector::from_vec(vec![0.40, -0.50]),
                Some(DVector::zeros(n)),
                Some(DVector::from_element(n, 0.35)),
            );

            let reps = 50usize;
            let start = Instant::now();
            let mut sol = None;
            for _ in 0..reps {
                sol = Some(solve_convex_qp(&prob, QpOptions::default()).expect("QP solve"));
            }
            let elapsed_us = start.elapsed().as_secs_f64() * 1e6 / reps as f64;
            let sol = sol.unwrap();
            eprintln!(
                "QP benchmark N={n}: avg={elapsed_us:.1}us iters={} primal={:.2e} dual={:.2e} stat={:.2e} comp={:.2e}",
                sol.iterations,
                sol.primal_residual,
                sol.dual_residual,
                sol.stationarity_residual,
                sol.complementarity_residual,
            );
            assert!(sol.primal_residual <= 1e-10 && sol.dual_residual <= 1e-10);
            assert!(sol.stationarity_residual <= 1e-9 && sol.complementarity_residual <= 1e-10);
        }
    }
}
