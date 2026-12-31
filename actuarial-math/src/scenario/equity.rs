//! Correlated equity index process (geometric Brownian motion).

/// GBM equity process parameters.
#[derive(Debug, Clone)]
pub struct EquityProcess {
    pub mu: f64,
    pub sigma: f64,
}

impl EquityProcess {
    /// Compute the monthly total return given a correlated normal draw.
    ///
    /// `dt` is the timestep in years (1/12 for monthly).
    /// `z` is a standard normal draw (already correlated via Cholesky).
    pub fn monthly_return(&self, dt: f64, z: f64) -> f64 {
        self.monthly_return_with_drift(dt, z, self.mu)
    }

    /// Monthly total return with an explicit annualized `drift`, overriding
    /// `self.mu` (esg-risk-neutral S6). Under the risk-neutral measure the
    /// generator passes the risk-free rate as `drift`. `monthly_return` delegates
    /// here with `self.mu`, so the real-world path is bit-for-bit unchanged.
    pub fn monthly_return_with_drift(&self, dt: f64, z: f64, drift: f64) -> f64 {
        crate::common::det_math::exp(
            (drift - self.sigma * self.sigma / 2.0) * dt + self.sigma * dt.sqrt() * z,
        ) - 1.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_return_with_zero_shock() {
        let eq = EquityProcess {
            mu: 0.08,
            sigma: 0.16,
        };
        let dt = 1.0 / 12.0;
        let ret = eq.monthly_return(dt, 0.0);
        // Expected: exp((0.08 - 0.0128) * 1/12) - 1 ≈ 0.0056
        let expected = ((0.08 - 0.0128) * dt).exp() - 1.0;
        assert!(
            (ret - expected).abs() < 1e-10,
            "Return with z=0: got {}, expected {}",
            ret,
            expected
        );
    }

    #[test]
    fn test_return_finite() {
        let eq = EquityProcess {
            mu: 0.08,
            sigma: 0.16,
        };
        let dt = 1.0 / 12.0;
        // Large positive and negative shocks
        assert!(eq.monthly_return(dt, 3.0).is_finite());
        assert!(eq.monthly_return(dt, -3.0).is_finite());
    }
}
