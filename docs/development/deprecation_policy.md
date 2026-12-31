# Deprecation Policy

## Overview

This document defines the standard deprecation lifecycle for the RIPS project. Following a consistent deprecation policy ensures users have adequate time to migrate their code while allowing the system to evolve and improve.

## Deprecation Lifecycle

### Timeline: 2 Release Cycles

When a function, type, or API is deprecated, it follows this standard lifecycle:

```
v0.N.0: Deprecation Introduced
   |
v0.N+1.0: Grace Period (Last version with deprecated code)
   |
v0.N+2.0: Removal (Breaking change)
```

### Example: v0.2.0 Deprecations

**v0.2.0** - Deprecation Introduction
- Old API marked with `#[deprecated]`
- Deprecation warnings introduced
- Both old and new APIs available
- Users start seeing warnings in their builds

**v0.3.0** - Grace Period
- Deprecated functions still available
- Warnings continue to remind users to migrate
- Final opportunity for migration
- Documentation updated to show new patterns

**v0.4.0** - Removal
- Deprecated functions removed from codebase
- Only new API available
- Breaking change requiring migration
- CHANGELOG clearly documents removals

## Marking APIs as Deprecated

### For Functions

```rust
#[deprecated(
    since = "0.2.0",
    note = "Use `from_params` instead for cleaner API"
)]
pub fn old_function(...) -> ... {
    // Implementation
}
```

### For Types

```rust
#[deprecated(
    since = "0.2.0",
    note = "Use `NewType` instead"
)]
pub struct OldType {
    // Fields
}
```

### For Modules

```rust
#[deprecated(
    since = "0.2.0",
    note = "Use `new_module` instead"
)]
pub mod old_module {
    // Module contents
}
```

## Documentation Requirements

When deprecating an API, you MUST:

1. **Add deprecation attribute** with version and migration note
2. **Update API documentation** to show new recommended approach
3. **Provide migration example** in deprecation note
4. **Document in CHANGELOG** under "Deprecated" section
5. **Update examples** to use new API
6. **Create migration guide** if deprecation is complex

### Example Documentation

```rust
/// Calculate something (deprecated)
///
/// # Deprecated
/// This function is deprecated since v0.2.0. Use [`new_function`] instead.
///
/// # Migration Example
/// ```rust
/// // Old way (deprecated)
/// let result = old_function(a, b, c, d);
///
/// // New way
/// let params = Params::new(a, b, c, d);
/// let result = new_function(params);
/// ```
#[deprecated(since = "0.2.0", note = "Use `new_function` instead")]
pub fn old_function(...) -> ... {
    // Implementation
}
```

## CHANGELOG Format

### During Deprecation (v0.N.0)

```markdown
## [0.2.0] - 2026-XX-XX

### Deprecated
- `OldFunction::method()` - Use `NewFunction::method()` instead
  - Will be removed in v0.4.0
- `OldType` - Use `NewType` instead
  - Will be removed in v0.4.0

### Added
- `NewFunction` - New implementation with cleaner API
- `NewType` - Replacement type with better ergonomics
```

### During Removal (v0.N+2.0)

```markdown
## [0.4.0] - 2026-XX-XX

### Breaking Changes
- Removed `OldFunction::method()` (deprecated in v0.2.0)
  - Migrate to `NewFunction::method()`
- Removed `OldType` (deprecated in v0.2.0)
  - Migrate to `NewType`
```

## Internal Code Policy

### Suppressing Internal Deprecation Warnings

When internal code needs to call deprecated functions (e.g., new API delegates to old implementation), use:

```rust
#[allow(deprecated)]
pub fn new_api(...) -> ... {
    // Can call deprecated internal functions without warnings
    old_internal_function(...)
}
```

**When to suppress:**
- New public API wraps deprecated private implementation
- Helper functions need to call deprecated methods
- Test code that validates backward compatibility

**When NOT to suppress:**
- Regular application code should migrate
- Examples should always use new API
- Public-facing code should be warning-free

## Migration Guides

For complex deprecations affecting multiple functions or requiring significant refactoring, create a dedicated migration guide:

**Location:** `docs/migrations/` or `docs/API_CHANGES_vX.Y.Z.md`

**Format:**
```markdown
# API Changes in v0.2.0

## Summary
Brief overview of changes and motivation.

## Migration Guide

### [Feature/Module Name]

**Status:** Deprecated in v0.2.0, will be removed in v0.4.0

**Old API (deprecated):**
```rust
// Example of old usage
```

**New API:**
```rust
// Example of new usage
```

**Why this change:**
Brief explanation of benefits.

## Complete Example

Full working example showing migration of a typical use case.
```

## Workspace-Specific Considerations

### insurance-core Deprecations

Changes to core accounting types require extra care:
- Ensure database migrations are coordinated
- Consider impact on ClickHouse schema
- Validate double-entry accounting invariants are maintained

### actuarial-math Deprecations

Changes to actuarial calculation functions:
- Must maintain numerical accuracy
- Require benchmark comparison (old vs new)
- Should include test coverage for both APIs during grace period

### Cross-Crate Deprecations

When deprecating types used across workspace members:
- Coordinate version bumps across all affected crates
- Update all internal usages before external announcement
- Provide clear migration path for each crate

## Exceptions to Policy

### Emergency Deprecations (Security/Critical Bugs)

If a security vulnerability or critical bug requires immediate removal:

1. **Deprecate immediately** with clear security warning
2. **Remove in next patch release** (v0.N.M+1)
3. **Document prominently** in CHANGELOG and security advisory
4. **Provide emergency migration guide**

```rust
#[deprecated(
    since = "0.1.1",
    note = "SECURITY: This function has a critical vulnerability. \
            Migrate to `secure_function` immediately. \
            Will be removed in v0.1.2."
)]
```

### Pre-1.0 Flexibility

Before reaching v1.0.0, the project may use shorter deprecation cycles (1 release) for rapid iteration, but this should be clearly communicated to users.

## Versioning and Semver

### Before 1.0.0 (Current: 0.x.x)
- Breaking changes allowed in minor versions (0.N.0)
- Deprecations follow 2-release cycle
- Major version stays at 0 until API is stable

### After 1.0.0
- Breaking changes only in major versions (N.0.0)
- Deprecations may span multiple minor versions
- Semver strictly followed

## Testing Requirements for Deprecations

When deprecating an API, ensure comprehensive test coverage:

1. **New API Tests**
   - Unit tests for new types
   - Integration tests for new methods
   - Edge cases and validation

2. **Deprecated API Tests**
   - Verify deprecated methods still work correctly
   - Test that deprecated methods call new implementation (redirect pattern)
   - Ensure backward compatibility is maintained

3. **Migration Tests**
   - Test that old usage patterns produce same results as new patterns
   - Validate migration examples from documentation

**Example:**
```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_new_api_with_params() {
        let params = Params::new(1, 2, 3);
        let result = new_function(params);
        assert_eq!(result, expected);
    }

    #[test]
    #[allow(deprecated)]
    fn test_deprecated_api_still_works() {
        let result = old_function(1, 2, 3);
        assert_eq!(result, expected);
    }

    #[test]
    #[allow(deprecated)]
    fn test_deprecated_redirects_to_new() {
        // Both should produce identical results
        let old_result = old_function(1, 2, 3);
        let params = Params::new(1, 2, 3);
        let new_result = new_function(params);
        assert_eq!(old_result, new_result);
    }
}
```

## Checking for Deprecated Usage

### As a Library User

```bash
# See all deprecation warnings in your code
cargo build

# Treat deprecation warnings as errors (CI)
RUSTFLAGS="-D deprecated" cargo build
```

### As a Library Maintainer

```bash
# Check for internal deprecated usage
cargo clippy --all-targets

# Fix internal usage with allow annotations
cargo clippy --fix --allow-dirty
```

## Communication Channels

When deprecating APIs:

1. **CHANGELOG** - Primary source of truth
2. **API Documentation** - In-code deprecation notices
3. **Release Notes** - Summarize deprecations
4. **Migration Guides** - For complex changes
5. **GitHub Discussions** - Community Q&A

## Review Schedule

This deprecation policy should be reviewed:
- Before each major version release
- Annually for minor updates
- When significant API changes are planned

Last reviewed: January 2026 (v0.1.0)

---

*This policy ensures a smooth evolution of RIPS while respecting users' need for stability and predictability.*
