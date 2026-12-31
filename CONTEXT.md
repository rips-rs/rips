# RIPS

The Rust Insurance Projection System: projects insurance policies month by month, values their reserves, and posts every financial event to a double-entry ledger.

## Language

### Projecting a policy

**March**:
A month-by-month run of one UL policy through the UL cycle, from a starting state until a termination rule or the horizon ends it.
_Avoid_: projection loop, path runner

**Outer march**:
The march that produces a policy's projected cash flows over the run, one month at a time.
_Avoid_: actual march, main loop

**Inner loop**:
A march started from a policy's state at a valuation date, or from issue, to value a reserve; reserve firings re-run it.
_Avoid_: valuation loop, reserve loop
