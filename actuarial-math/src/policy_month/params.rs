//! Reading a `[products.<CODE>]` section's `params` for the driver's
//! families (ISWL, par WL), with errors that name the product and the
//! parameter (`spec/iswl` REQ-303, `spec/par-wl` REQ-503).

use crate::error::{ActuarialError, ActuarialResult};
use crate::product::mappings::ProductSection;

/// Parameter reads with REQ-303's errors: the product and the parameter.
pub(super) struct Params<'a> {
    pub kind: &'a str,
    pub code: &'a str,
    pub section: &'a ProductSection,
}

impl Params<'_> {
    pub fn missing(&self, name: &str) -> ActuarialError {
        ActuarialError::MissingData(format!(
            "product '{}' (kind '{}') is missing required parameter '{name}'",
            self.code, self.kind
        ))
    }

    pub fn invalid(&self, name: &str, why: &str) -> ActuarialError {
        ActuarialError::MissingData(format!("product '{}': parameter '{name}' {why}", self.code))
    }

    pub fn string(&self, name: &str) -> ActuarialResult<&str> {
        self.section
            .params
            .get(name)
            .ok_or_else(|| self.missing(name))?
            .as_str()
            .ok_or_else(|| self.invalid(name, "must be a string"))
    }

    pub fn number(&self, name: &str) -> ActuarialResult<Option<f64>> {
        let Some(v) = self.section.params.get(name) else {
            return Ok(None);
        };
        let f = v
            .as_float()
            .or_else(|| v.as_integer().map(|i| i as f64))
            .ok_or_else(|| self.invalid(name, "must be a number"))?;
        if !f.is_finite() || f < 0.0 {
            return Err(self.invalid(name, "must be a non-negative number"));
        }
        Ok(Some(f))
    }

    /// A required rate in `[0, 1]`.
    pub fn rate(&self, name: &str) -> ActuarialResult<f64> {
        let r = self.number(name)?.ok_or_else(|| self.missing(name))?;
        if r > 1.0 {
            return Err(self.invalid(name, "must be a rate between 0 and 1"));
        }
        Ok(r)
    }

    pub fn optional_rate(&self, name: &str) -> ActuarialResult<f64> {
        match self.number(name)? {
            Some(r) if r > 1.0 => Err(self.invalid(name, "must be a rate between 0 and 1")),
            r => Ok(r.unwrap_or(0.0)),
        }
    }

    pub fn optional_amount(&self, name: &str) -> ActuarialResult<f64> {
        Ok(self.number(name)?.unwrap_or(0.0))
    }

    pub fn numbers(&self, name: &str) -> ActuarialResult<Vec<f64>> {
        let v = self
            .section
            .params
            .get(name)
            .ok_or_else(|| self.missing(name))?;
        let bad = || self.invalid(name, "must be an array of numbers");
        v.as_array()
            .ok_or_else(bad)?
            .iter()
            .map(|x| {
                x.as_float()
                    .or_else(|| x.as_integer().map(|i| i as f64))
                    .ok_or_else(bad)
            })
            .collect()
    }
}
