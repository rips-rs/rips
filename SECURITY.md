# Security Policy

## Supported Versions

We provide security updates for the following versions:

| Version | Supported          |
| ------- | ------------------ |
| 0.1.x   | :white_check_mark: |

## Reporting a Vulnerability

We take the security of RIPS seriously. If you discover a security vulnerability, please follow these steps:

### How to Report

**Please do NOT report security vulnerabilities through public issues.**

Instead, please report vulnerabilities by:

1. **Email**: Send details to the project maintainer (check repository for current contact)
2. **Direct contact**: Reach the maintainer privately on GitHub (`https://github.com/rips-rs/rips`) rather than opening a public issue

### What to Include

Please include the following information in your report:

- Type of vulnerability
- Full paths of source file(s) related to the vulnerability
- Location of the affected source code (tag/branch/commit or direct URL)
- Step-by-step instructions to reproduce the issue
- Proof-of-concept or exploit code (if possible)
- Impact of the vulnerability, including how an attacker might exploit it

### Response Timeline

- **Initial Response**: Within 48 hours of report submission
- **Status Update**: Within 7 days with assessment and preliminary timeline
- **Fix Timeline**: Depends on severity and complexity
  - Critical: 7-14 days
  - High: 14-30 days
  - Medium: 30-60 days
  - Low: 60-90 days

### Disclosure Policy

- Security vulnerabilities will be disclosed publicly after a fix is available
- We request that you do not publicly disclose the vulnerability until we have released a fix
- We will credit you in the security advisory (unless you prefer to remain anonymous)

## Security Best Practices

When using RIPS in production:

1. **Keep Dependencies Updated**: Regularly run `cargo update` and `cargo audit`
2. **Pin Versions**: Use exact version pinning in production
3. **Review Deprecation Warnings**: Deprecated APIs may have security implications
4. **Input Validation**: Always validate input data before passing to library functions
5. **Database Security**:
   - Use SSL/TLS for PostgreSQL and ClickHouse connections
   - Never expose database credentials in logs or error messages
   - Use least-privilege database accounts

## Known Security Considerations

### Data Validation

- The actuarial calculation library assumes input data (mortality rates, interest rates) is already validated
- Callers are responsible for sanitizing data from external sources
- Invalid inputs may cause panics or incorrect calculations rather than returning errors
- The `validation/` module provides input sanitization utilities

### Numerical Precision

- Actuarial calculations involve floating-point arithmetic
- Accumulation of rounding errors is expected and should be accounted for in validation
- Critical calculations should use appropriate precision thresholds
- Financial calculations that require exact precision should use `rust_decimal`

### Database Security

- Connection strings should be loaded from environment variables, not hardcoded
- Use the `DatabaseConfig::safe_connection_url()` method for logging (masks password)
- ClickHouse connections should use TLS in production
- PostgreSQL connections should enforce SSL mode

### Projection Data Integrity

- Projection runs generate millions of transactions
- Use transaction-level validation (double-entry balance checks)
- Implement audit trails via the lineage tracking system
- Consider cryptographic fingerprinting for regulatory compliance

## Dependency Audit

We regularly audit dependencies using `cargo audit`. Current status:

```bash
cargo audit
```

Run this command to check for known vulnerabilities in dependencies.

## Security Updates

Security updates will be:

1. Released as patch versions (e.g., 0.1.0 -> 0.1.1)
2. Documented in CHANGELOG.md with `[SECURITY]` prefix
3. Announced through GitHub Security Advisories
4. Tagged with appropriate CVE identifiers when applicable

## Scope

### In Scope

- Memory safety issues
- SQL injection vulnerabilities
- Numerical accuracy bugs that could cause financial miscalculations
- Dependency vulnerabilities
- Input validation bypasses
- Data integrity issues in storage
- Authentication/authorization bypasses (when implemented)
- Credential exposure in logs or errors

### Out of Scope

- Issues in example code or documentation
- Issues requiring social engineering
- Denial of service through resource exhaustion (expected for large projection runs)
- Theoretical vulnerabilities without proof of exploitability
- Issues in development-only dependencies

## Secure Development Guidelines

### For Contributors

1. **Never commit credentials**: Use `.env` files (gitignored) for local development
2. **Validate all external input**: Use the validation module for untrusted data
3. **Use parameterized queries**: Never concatenate user input into SQL
4. **Log safely**: Never log sensitive data (passwords, PII, financial details)
5. **Handle errors gracefully**: Don't expose internal details in error messages

### For Reviewers

1. **Check for credential exposure**: Look for hardcoded secrets or logged credentials
2. **Verify input validation**: Ensure untrusted input is validated before use
3. **Review SQL queries**: Confirm parameterized queries are used
4. **Check error handling**: Ensure errors don't leak sensitive information

## Contact

For security-related questions or concerns, please:

1. Review closed security issues (if any) on GitHub (`https://github.com/rips-rs/rips`)
2. Contact the maintainers privately through the repository

Thank you for helping keep RIPS and its users safe!
