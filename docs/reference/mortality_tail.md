# The mortality tail: what happens past the end of a table

A mortality table runs out before a projection does. This is what RIPS does
about it, and why.

## The rule, in one line

**Stated rates are honoured to attained age 120; from there the last honoured
rate grades linearly to 1.0 over five years, so nobody survives attained age
125.**

| Attained age | q (from a 0.40 terminal rate) | Survivors, given alive at 120 |
|---|---|---|
| 120 | 0.40 — the table's own | 1.0000 |
| 121 | 0.52 | 0.6000 |
| 122 | 0.64 | 0.2880 |
| 123 | 0.76 | 0.1037 |
| 124 | 0.88 | **0.0249** |
| 125 | **1.00** | 0.0030 |
| 126 | — | **0** |

A very unlikely 124 stays reachable. 126 is not.

It lives in `rate_table_to_mortality_table`
(`flexible-engine/src/valuation_assumptions.rs`), which is the one conversion
every product's mortality passes through.

## Why a table needs a tail at all

**Real tables are triangular.** Every issue age ends at roughly the same
attained age, so the number of durations shrinks as the issue age rises:
`2012_iam_basic_anb` gives issue age 0 **122** durations and issue age 60 only
**62**.

**The loader stores a rectangle.** `load_rate_table_from_csv` builds the full
`(age × duration)` grid with `build_with_fill(0.0)` and writes the CSV's rows
into it. Every cell the file never had keeps a rate of **exactly zero**.

**And those cells are reachable.** `MortalityTable::calculate_offset` refuses
only a duration past the *global* maximum, not past the issue age's own. So a
lookup one year past issue age 60's extent succeeded and returned `Some(0.0)`.

A mortality rate of zero is not a small number. It is **immortality**: the
survivor never leaves the block, and a deferred annuity's account value
compounds against nothing. It surfaced as an account value that fell for sixty
years and then turned back upward.

## Why the grade, and why the cap as well

Two weaker answers were tried first and are worth recording, because each looks
sufficient until measured.

**Holding the terminal rate** removes the zero but not the problem.
`2012_iam_basic_anb` is capped at **0.40 everywhere** — no rate anywhere in the
file reaches 1.0 — so a held rate takes **54 years** to decay a life below the
in-force floor. Immortal becomes *attained age 175*.

**Grading without a cap** fails for a different reason: the grade starts where
the table *stops*, and this table does not stop where it should. It states
**fifty durations for issue age 120** — a real, stated rate at attained age
**169** — and fifty for issue age 110, reaching 159. Those are not gaps, so the
grade never fires. A survivor reached **174**.

Hence both: grade the tail, and cap the age at which the table is believed.

## What is deliberately not enforced

**Rate levels, at any age.** A company may hold whatever mortality basis it
likes, and a test asserting q at some age would fail a legitimate assumption
change while catching nothing that matters. The invariant RIPS enforces is that
**survivorship reaches zero** — not that any particular rate is any particular
value.

**A per-product limiting age.** A product cannot declare one, and does not need
to. Some systems let a life ride to 150; there is no evidence of anyone holding
an insurance product past **110**, so the machinery would earn nothing. The
universal cap at 125 is the answer for every product.

Note the two chassis differ in a way that is easy to misread as a gap: the UL
engine terminates a policy at `product.maturity_age` (typically 121), which is
a **contract** term — the policy endows and pays out. The annuity chassis has
no such term because a deferred annuity does not mature at an age. The tail
above is what ends an annuitant, and it is a **mortality** rule rather than a
contract one.

**An age with no stated rate at all.** Its zeros stay zero. There is no
terminal rate to grade from, and inventing one would be worse than the gap.

## Why this rule sits with mortality and not with the loader

"Zero means absent" is safe **for mortality**: a rate of exactly 0.0 is not an
actuarially meaningful assumption, so there is nothing real to confuse it with.

It is **not** safe in general. A lapse table's zero is a genuine "nobody
lapses", and grading it to certainty would be absurd. The rule therefore lives
in the mortality conversion, where the semantics are known, rather than in the
shared CSV loader.

## The calibration behind the numbers

The figures that informed the rule, recorded because they explain the choices
rather than because anything enforces them:

- **Population mortality at attained 80–84 is about 6,000 per 100,000.** The
  shipped annuitant table gives **3,693–5,915** across those ages — just under,
  which is what annuitant selection should do. The table is sound where it
  matters; only its tail was wrong.
- **CDC reports about 250,000 deaths of people over 100** in the US across
  2018–2024 — roughly 36,000 a year against a centenarian population near
  80,000, implying a blended 100+ rate near **0.45**. The same order as the
  table's 0.40 cap, so that cap is about right *at* 100 and wrong only as a
  permanent ceiling.
- **Real mortality is exponential past 102**, and there is no chance an insured
  lives past 120.
- Reference: [SSA period life table](https://www.ssa.gov/oact/STATS/table4c6.html).

## Known data defect, worked around rather than fixed

`2012_iam_basic_anb` stating rates out to attained age **169** is wrong in the
file, not just in the code. The cap makes it harmless — nothing past 120 is
read — but a re-extract would remove the need for that particular guard.

## Where it is pinned

| Test | What it holds |
|---|---|
| `a_terminal_rate_grades_to_certainty_over_five_years` | the grade's shape, and that the last step is *exactly* 1.0 |
| `no_issue_age_outlives_its_own_table_by_more_than_the_grade` | survivorship reaches zero; no issue age passes ~130 |
| `an_age_with_no_stated_rate_is_not_given_one` | an empty row does not borrow a neighbour's rate |

Full history: [spec/inforce-threshold](../../spec/inforce-threshold/).
