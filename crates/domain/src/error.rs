use std::borrow::Cow;
use std::fmt;

/// A value that breaks a domain rule.
///
/// `field` names the input that was rejected, as a dotted path into the request (`source.url`);
/// `reason` says why in words an operator can act on. Most fields are fixed names; the transport
/// layer builds paths for errors it finds while reading a body, hence the `Cow`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{field}: {reason}")]
pub struct ValidationError {
    pub field: Cow<'static, str>,
    pub reason: String,
}

impl ValidationError {
    pub fn new(field: impl Into<Cow<'static, str>>, reason: impl Into<String>) -> Self {
        Self {
            field: field.into(),
            reason: reason.into(),
        }
    }
}

/// One or more rejected values, so a form can show every problem at once instead of one per
/// round trip. Never empty.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub struct ValidationErrors(Vec<ValidationError>);

impl ValidationErrors {
    pub fn as_slice(&self) -> &[ValidationError] {
        &self.0
    }

    pub fn into_vec(self) -> Vec<ValidationError> {
        self.0
    }
}

impl From<ValidationError> for ValidationErrors {
    fn from(error: ValidationError) -> Self {
        Self(vec![error])
    }
}

impl fmt::Display for ValidationErrors {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, error) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str("; ")?;
            }
            write!(f, "{error}")?;
        }
        Ok(())
    }
}

/// Collects the outcome of several field checks and reports every failure together.
///
/// ```
/// use stonefly_domain::{ValidationError, Validator};
///
/// let mut v = Validator::default();
/// let a = v.check(Ok::<_, ValidationError>(1));
/// let b = v.check(Err::<i32, _>(ValidationError::new("b", "is wrong")));
/// let result = v.finish(|| Some(a? + b?));
/// assert_eq!(result.unwrap_err().to_string(), "b: is wrong");
/// ```
#[derive(Debug, Default)]
pub struct Validator {
    errors: Vec<ValidationError>,
}

impl Validator {
    /// Keeps the value of a passing check; records the error of a failing one.
    pub fn check<T>(&mut self, result: Result<T, ValidationError>) -> Option<T> {
        match result {
            Ok(value) => Some(value),
            Err(error) => {
                self.errors.push(error);
                None
            }
        }
    }

    /// As [`Self::check`], for a check that can fail on several fields.
    pub fn check_all<T>(&mut self, result: Result<T, ValidationErrors>) -> Option<T> {
        match result {
            Ok(value) => Some(value),
            Err(errors) => {
                self.errors.extend(errors.0);
                None
            }
        }
    }

    pub fn push(&mut self, error: ValidationError) {
        self.errors.push(error);
    }

    /// Every recorded error, or the value `build` assembles from the checked parts. `build`
    /// only runs when every check passed, so the `Option`s it unwraps with `?` are all `Some`.
    pub fn finish<T>(self, build: impl FnOnce() -> Option<T>) -> Result<T, ValidationErrors> {
        if !self.errors.is_empty() {
            return Err(ValidationErrors(self.errors));
        }
        build().ok_or_else(|| {
            ValidationErrors::from(ValidationError::new(
                "request",
                "is incomplete: a required part was rejected without a reason",
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validator_reports_every_failure_in_order() {
        let mut v = Validator::default();
        let a = v.check(Err::<u8, _>(ValidationError::new("a", "bad a")));
        let b = v.check_all(Err::<u8, _>(ValidationErrors(vec![
            ValidationError::new("b", "bad b"),
            ValidationError::new("c", "bad c"),
        ])));
        v.push(ValidationError::new("d", "bad d"));

        let errors = v.finish(|| Some((a?, b?))).unwrap_err();

        let fields: Vec<_> = errors.as_slice().iter().map(|e| e.field.as_ref()).collect();
        assert_eq!(fields, ["a", "b", "c", "d"]);
        assert_eq!(errors.to_string(), "a: bad a; b: bad b; c: bad c; d: bad d");
        assert_eq!(errors.into_vec().len(), 4);
    }

    #[test]
    fn validator_builds_the_value_when_every_check_passes() {
        let mut v = Validator::default();
        let a = v.check(Ok::<_, ValidationError>(2));
        let b = v.check_all(Ok::<_, ValidationErrors>(3));
        assert_eq!(v.finish(|| Some(a? * b?)), Ok(6));
    }

    #[test]
    fn a_builder_that_comes_up_empty_is_still_an_error() {
        let v = Validator::default();
        let errors = v.finish(|| None::<u8>).unwrap_err();
        assert_eq!(errors.as_slice()[0].field, "request");
    }
}
