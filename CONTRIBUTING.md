# Contributing to RIPS

Thank you for your interest in contributing to the Rust Insurance Projection System! This document provides guidelines and workflows for contributing.

## Quick Start

### 1. Find an Issue
Browse [open issues](https://github.com/rips-rs/rips/issues) or create a new one:
- `good first issue` - Great for newcomers
- `enhancement` - New features
- `bug` - Bug fixes
- `refactoring` - Code improvements

### 2. Claim the Issue
Comment on the issue to let others know you're working on it — on GitHub, or with the `gh` CLI:
```bash
gh issue comment <issue-number> --body "I'll work on this"
```

### 3. Create a Branch
```bash
# Update main
git checkout master
git pull origin master

# Create feature branch
git checkout -b feature/issue-XX-short-description
# or
git checkout -b fix/issue-XX-bug-name
```

### 4. Make Changes
- Use the issue's implementation checklist to track your progress
- Check off items as you complete them
- See [Development Workflow](#development-workflow) below for detailed steps

### 5. Create Pull Request
```bash
# Push your branch
git push -u origin feature/issue-XX-short-description
```
Then open the pull request on GitHub, or with the `gh` CLI:
```bash
gh pr create --title "Add feature XYZ (fixes #XX)" \
  --body "Description of changes. Closes #XX"
```

---

## Development Workflow

### Setup
```bash
# Clone the repository
git clone https://github.com/rips-rs/rips.git
cd rips

# Install Rust (if needed)
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh

# Verify setup
cargo --version
rustc --version

# Set up environment
cp .env.example .env
# Edit .env with your database credentials

# Install git hooks (recommended)
./scripts/install-hooks.sh
```

### Database Services

The project uses PostgreSQL and ClickHouse for integration tests. Database integration tests are `#[ignore]`-guarded by default; run them with `cargo test -- --ignored` against your own PostgreSQL + ClickHouse instances.

### Development Cycle
```bash
# 1. Check compilation
cargo check

# 2. Run tests
cargo test

# 3. Check code style
cargo fmt --check

# 4. Run linter (matches CI quality gate, including GPU-gated code)
cargo clippy --workspace --all-features --all-targets -- -D warnings

# 5. Build release (for performance-critical changes)
cargo build --release
```

### Full Validation Pipeline
For important changes, run the complete validation pipeline:

```bash
# Recommended sequence
cargo check                    # ~30s - Must pass
cargo test                     # ~2-5min - All tests must pass
cargo clippy --workspace --all-features --all-targets -- -D warnings  # No warnings
cargo build --release          # Release build
cargo audit                    # Security check (if dependencies changed)
```

### Documenting Decisions

When making significant architectural or implementation decisions, capture them in the training data:

```bash
# Add training-data/decisions/<id>.json
```

**When to document:**
- Choosing between architectural approaches
- Rejecting an alternative (and why)
- Context-dependent patterns (when X applies vs Y)
- Performance tradeoffs
- Non-obvious design choices

**Format:**
```json
{"id": "impl-XXX", "category": "implementation", "subcategory": "topic", "type": "positive", "q": "Why did we choose X?", "a": "Selected X because... (2-3 sentences)"}
```

**Types:**
- `positive` - Decision made, explain why
- `boundary` - Option rejected, explain why not
- `context` - Depends on situation, explain when each applies

See [training-data/README.md](training-data/README.md) for full format details and ID conventions.

---

## Security Hooks

RIPS includes pre-commit hooks to prevent accidental commits of sensitive data.

### Installing Hooks
```bash
./scripts/install-hooks.sh
```

### What the Hooks Check
- **Blocked files**: `.env`, `credentials.json`, private keys (`*.pem`, `*.key`)
- **Secret patterns**: Private key headers, hardcoded passwords
- **Warnings**: Potential secrets in code (for manual review)

### Bypassing Hooks
If you have a legitimate reason to commit something the hook flags:
```bash
git commit --no-verify -m "message"
```

Use with caution - ensure no actual secrets are being committed.

---

## Code Guidelines

### Rust Style
- **Formatting:** Use `cargo fmt` (follows rustfmt defaults)
- **Naming:** Follow [Rust naming conventions](https://rust-lang.github.io/api-guidelines/naming.html)
- **Documentation:** All public APIs must have doc comments (`///`)
- **Error Handling:** Use `Result` types, avoid `panic!` in library code

### Code Quality Standards
- All tests passing
- Zero clippy warnings for new code
- Zero deprecation warnings in internal code
- Code formatted with `cargo fmt`
- Documentation updated
- Examples added/updated (when appropriate)

### Architecture Principles
RIPS follows specific architectural patterns - see [AGENTS.md](AGENTS.md) for details:

1. **Sync-First Design**: Keep async at boundaries, computation cores are synchronous
2. **Accounting-Centric**: Every financial event is an immutable double-entry transaction
3. **Separation of Concerns**:
   - `insurance-core/` - Shared types, database, accounting
   - `actuarial-math/` - Pure math and projection logic (no database dependencies)
   - `src/` - Application layer and API

### Performance Considerations
This system processes large-scale insurance projections:
- Prefer immutable data structures for parallel processing
- Use `#[inline]` for small, hot-path functions
- Consider cache locality for data structures
- Benchmark performance-critical changes
- Use `Arc<T>` for shared reference data

---

## Commit Message Format

Use [Conventional Commits](https://www.conventionalcommits.org/):

```
<type>: <short summary>

<optional body>

<optional footer>
```

### Types
- `feat:` - New feature
- `fix:` - Bug fix
- `docs:` - Documentation changes
- `refactor:` - Code refactoring
- `test:` - Test additions/changes
- `perf:` - Performance improvements
- `chore:` - Build process, dependencies, etc.

### Examples
```bash
# Simple feature
git commit -m "feat: Add mortality table loading for actuarial-math"

# Bug fix with details
git commit -m "fix: Correct discount factor calculation in present value

The discount factor was incorrectly applied when policy year
exceeded the projection horizon.

Fixes #42"

# Breaking change
git commit -m "refactor!: Migrate CashFlowProjector to FixedProductEngine

BREAKING CHANGE: CashFlowProjector has been replaced with
FixedProductEngine in the actuarial-math crate.

See migration guide in docs/API_CHANGES_v0.2.0.md

Closes #16"
```

### Linking Issues
Always reference the issue number:
- `Closes #XX` - Closes issue when PR merges
- `Fixes #XX` - Same as Closes
- `Relates to #XX` - Links without closing

---

## Pull Request Process

### Before Creating PR

**Required Checklist:**
- [ ] All tests pass (`cargo test --workspace`)
- [ ] Code formatted (`cargo fmt`)
- [ ] No clippy warnings (`cargo clippy --workspace --all-features --all-targets -- -D warnings`)
- [ ] `docs/implementation/completed_features.md` updated — **this is the record**
- [ ] Documentation updated (per-crate `AGENTS.md`, `docs/` reference pages)
- [ ] Commit messages reference issue number
- [ ] Significant decisions documented in `training-data/decisions/<id>.json`
- [ ] CHANGELOG.md updated — **only** for changes a user of a built engine would
      notice: a new or changed config key, a changed default, a changed output, a
      fixed user-visible defect

**CI skips markdown-only changes.** A PR touching nothing but `.md` files reports no
check rather than a passing one — the workflow does not run, because nothing in the
build reads markdown. That is deliberate; see the comment at the top of
`.github/workflows/ci.yml`, including the condition that would make it unsafe.

Root `Cargo.toml` sets `default-members` to all five workspace packages (`.`,
`insurance-core`, `actuarial-math`, `flexible-engine`, `demo`), so a bare
`cargo test` from the repo root covers the full workspace. Still pass
`--workspace` explicitly when running from inside a member directory, and keep
`--all-features --all-targets` on `cargo clippy` so GPU-gated code and tests are
linted too. See `AGENTS.md` §4 (Quality gate).

**On the catalog versus the CHANGELOG.** `completed_features.md` is the authoritative
per-feature record: what was built, what was decided, what was measured, what was
deliberately left out. It is the file to read and the file to write. The CHANGELOG is
release notes — narrower on purpose, and empty for work that changes nothing a user
can see.

That split is written down because the previous wording did not survive contact with
practice: the CHANGELOG went three months and sixty catalog-touching commits without
an entry while the catalog was kept current throughout. A checklist item skipped that
consistently is describing a process nobody runs; the fix is to say what the project
actually does and require that.

### Creating the PR

1. **Push your branch:**
   ```bash
   git push -u origin feature/issue-XX-name
   ```

2. **Create the PR** on GitHub, or with the `gh` CLI:
   ```bash
   gh pr create --title "..." --body "..."
   ```

3. **Fill out the template completely**
   - Describe changes clearly
   - Mark all relevant checkboxes
   - Add examples/screenshots if helpful

### PR Review Process

1. **Automated checks** will run (when CI is enabled)
2. **Code review** by maintainer(s)
3. **Address feedback** - push additional commits as needed
4. **Final approval** and merge

### After Merge

- Your branch will be deleted automatically
- Issue will close automatically (if you used `Closes #XX`)
- Update your local repository:
  ```bash
  git checkout master
  git pull origin master
  git branch -d feature/issue-XX-name
  ```

---

## Deprecation Guidelines

When proposing or implementing deprecations, follow the [Deprecation Policy](docs/development/deprecation_policy.md).

### Key Requirements

**2-Release-Cycle Timeline:**
- v0.X.0: Introduce new API, deprecate old API
- v0.X+1.0: Grace period (both available)
- v0.X+2.0: Remove old API

**Deprecation Checklist:**
- [ ] New API implemented and tested
- [ ] Old API marked with `#[deprecated(since = "x.y.z", note = "Use ... instead")]`
- [ ] Migration note includes code example
- [ ] Both old and new APIs tested
- [ ] Old API redirects to new API (backward compatible)
- [ ] CHANGELOG updated with deprecation notice
- [ ] Examples updated to show new API
- [ ] Migration guide created (for complex changes)

---

## Documentation

### Code Documentation
- **Public APIs:** Must have `///` doc comments with examples
- **Modules:** Add module-level docs in `mod.rs`
- **Examples:** Include `# Examples` section in doc comments

```rust
/// Calculate the present value of a future cash flow
///
/// # Arguments
/// * `amount` - The future cash flow amount
/// * `rate` - The discount rate (as decimal, e.g., 0.05 for 5%)
/// * `periods` - Number of periods
///
/// # Returns
/// The present value of the cash flow
///
/// # Examples
/// ```
/// use actuarial_math::interest::present_value;
///
/// let pv = present_value(100.0, 0.05, 10);
/// assert!((pv - 61.39).abs() < 0.01);
/// ```
pub fn present_value(amount: f64, rate: f64, periods: u32) -> f64 {
    // Implementation
}
```

### User Documentation
Update relevant documentation in `docs/`:
- API reference guides
- Migration guides (for deprecations)
- Examples in `examples/`
- README.md (for major features)

---

## Testing

### Test Requirements
- **Unit tests:** For individual functions/methods
- **Integration tests:** For complete workflows
- **Doc tests:** Examples in documentation must be valid

### Running Tests
```bash
# All tests
cargo test

# Specific workspace member
cargo test -p insurance-core
cargo test -p actuarial-math

# Specific test
cargo test test_name

# With output
cargo test -- --nocapture

# Single-threaded (for debugging)
cargo test -- --test-threads=1
```

### Test Organization
```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_something() {
        // Arrange
        let input = setup_test_data();

        // Act
        let result = function_under_test(input);

        // Assert
        assert_eq!(result, expected);
    }
}
```

---

## Workspace Structure

RIPS is organized as a Cargo workspace:

```
rips/
├── Cargo.toml              # Workspace root (default-members = all 5 crates)
├── src/                    # Engine library (src/engine.rs) and binaries (rips-engine, rips-data)
├── insurance-core/         # Accounting, database clients, ALM orchestrator, asset modeling
├── actuarial-math/         # Pure actuarial math, fixed/annuity drivers, ESG, GPU kernels
│   └── src/
│       ├── mortality/      # Mortality tables, adjustments, generational improvements
│       ├── interest/       # Yield curves, annuities, present values
│       ├── decrement/      # Multi-decrement (disability, lapse)
│       ├── parallel/       # Parallel processing infrastructure
│       ├── policy_month/   # Fixed life, ISWL, par WL, and deferred annuity drivers
│       ├── scenario/       # CIR/GOES ESG, equity regimes, credit spreads, AIRG
│       └── gpu/            # wgpu compute shaders (UL, VA, RILA, IUL)
├── flexible-engine/        # Universal Life cycle driver, reserve recipes, UL/product TOMLs (ADR-004)
├── demo/                   # Runnable demos and regression benchmarks
├── rips-server/            # Go coordination server, dashboard, audit portal, pruner
├── docs/                   # Documentation
├── spec/                   # Feature specifications
└── migrations/             # PostgreSQL and ClickHouse database migrations
```

When making changes:
- **Pure math / fixed & annuity drivers / ESG / GPU**: Work in `actuarial-math/`
- **UL cycle driver / reserve recipes / TOML configs**: Work in `flexible-engine/`
- **Database / accounting / ALM / assets**: Work in `insurance-core/`
- **Engine CLI / worker HTTP boundary**: Work in `src/`
- **Go coordination / audit portal / pruner**: Work in `rips-server/`

---

## Getting Help

- **Questions about the code:** Open a discussion
- **Bug reports:** Use the bug report template
- **Feature requests:** Use the feature request template

---

## Code of Conduct

- Be respectful and constructive in all interactions
- Focus on the code and ideas, not individuals
- Welcome newcomers and help them learn
- Assume good intentions

---

## Thank You!

Your contributions help make RIPS better for everyone. Whether it's:
- Fixing a bug
- Adding a feature
- Improving documentation
- Writing tests
- Suggesting improvements

Every contribution is valuable and appreciated!

---

*For maintainers: See internal documentation in [docs/development/](docs/development/) for release processes and advanced workflows.*
