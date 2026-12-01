# Candidate numeric representation and limits (Archived)

> **Status: Archived / unadopted pure policy candidate.** Superseded in production by
> `machine-tools/rust-slots-delivery`. The overloaded magic-offset `f64` sentinel wire
> encoding (`±(1024+n)`) documented below belongs solely to this archived candidate and
> is not used by production callers or state files; mixing these tagged numeric credits
> with `machine-tools/rust-slots-delivery` is unsupported.

The existing state object keeps only target and a per-instance numeric credit
object. This candidate adds no field, special key, cache or state file. Keys,
minimums, explicit minimum order and ordered whole-part ties retain their input
meaning. Total slots use compensated summation followed by ties-to-even rounding.
Nonnegative finite parts and exact-integer-representable totals are required.

Numbers in [-2,2] are legacy credits. When all active entries are legacy or absent,
the first allocation retains the incumbent remainder-plus-credit ranking, minimum
and whole assignment. Its returned credits enter the new representation; legacy
credit does not establish a historical last award or tenure. This migration is a
reset of unavailable age, not reconstruction of historical waiting.

An integer +(1024+age) is waiting age in committed evaluations; -(1024+count),
count>=1, is consecutive nominal spare tenure. Active values in the gap, fractional
tags, nonfinite values and negative zero-count tags refuse. Inactive credit entries
are dropped, as in the incumbent; rejoining does not recover their old age.
There is no waiting clamp.
Every encoded integer must fit at or below 2^53-1. Advancing beyond that limit
returns `UnrepresentableAge` without an allocation or input mutation; it never
silently rounds, wraps or saturates waiting. This finite numeric contract cannot
represent mathematically unbounded history. No guarantee extends past refusal.

An eligible spare recipient has part greater than its minimum/whole baseline.
Unexpired tenures keep their spare while eligibility and spare capacity permit.
Forced contraction retains older eligible tenures first, with lexical ties. A
mandatory minimum or capacity change can override tenure. Free awards rank
(waiting age+1)*full input part, then lexical key. Expired holders restart at age0;
new arrivals have no fabricated history. This is explicitly full-part weighting,
not the old remainder/deficit average. It may change average extra-slot shares
after baseline allocation. That tradeoff requires independent policy review.

The example tenure10 is exercised only in controls. There is no default tenure,
wall-clock promise, throughput estimate or operating choice. Positive eligibility,
available spare capacity, persisted state and continued committed passes are
necessary for service. The controls establish concrete finite encounters, not a
uniform pass bound for arbitrary weight ratios or changing inputs.

For independent review, this conservative conditional argument is part of the
candidate construction. Let M be the fixed number of eligible keys, N the fixed
tenure, K>=1 the fixed spare count, w a waiting key's positive part and W the
largest eligible part. Assume valid state, fixed baseline/eligibility, successful
committed evaluations and sufficient exact counter range throughout. Put D=M*N.
Once this key's age A satisfies A*w > 2*W*(D+1), another recipient awarded within
the next D passes cannot win a second free award in that interval: its reset
waiting age is at most D, so its score is at most W*(D+1), below the waiting key's
score. At least one tenure expires within every N passes, hence D passes provide
at least M free awards. Only M-1 other keys can take one each; the waiting key
must be served. A conservative proposed waiting bound is therefore
ceil(2*W*(D+1)/w)+1+D passes, provided every required age is representable and
comparisons retain the stated strict margin. The factor2 supplies a comparison
margin; it is not an operating resource multiplier. Independent reviewers must
check this argument and its finite-arithmetic premises. It grants no bound when
there is no spare, a part vanishes, inputs change, commits fail, the counter
range is insufficient, or demand transfers redefine what holding means.

The retained five-contender/two-spare short-rotation input has a control with
tenure1. Its old ten-pass all-contenders assertion is incompatible with tenure10:
the first two awards occupy the available spares for ten passes. This changed
expectation is explicit, not a claim that every old rotation test is unchanged.

Preview uses the same pure function and input state and discards returned credit.
Repeating it cannot age or commit the state. The installed preview still calls
the incumbent until a legitimate binding joins BOTH allocation and preview.
Mixing an incumbent preview with candidate encoded credits changes its decision
and is not qualified. Mixed old/new committing allocators are unsupported.

All tagged values remain finite numeric inputs to the incumbent formula. Its
next pass clamps them back to [-2,2], preserving the old state shape and budget
rules; it loses candidate tenure/age. The controls exercise this through a
test-only incumbent equation model. They do not qualify the real installed
interpreter, publisher, command context or an operating rollback. Real caller
and rollback encounters remain separate prerequisites. This rollback reasoning
concerns only the identified incumbent, which machine-tools has since retired.
Current production carries a numeric pass index and its own `_spare_rotation`
object instead of the per-instance credit object, so nothing in it reads,
migrates or rolls back these tagged credits (see SOURCE.md).

Demand pass-down belongs to the existing caller. This candidate protects a
nominal spare award, not a physical recipient after demand transfers. It neither
stops running work nor changes draining: a lowered allocation is only an output.
Actual demand/tenure meaning and mixed-caller migration must be selected before
adoption. Numeric-shape compatibility alone is not semantic policy acceptance.

Parent-link keys must be normalized and resolved by the existing caller. Only a
canonical runtime adapter's confirmed stopped observation may become
`ConfirmedStopped`. Unknown, absent, missing observations, control Stop and PID
absence are not interchangeable. No reader/decoder/attribution producer is
implemented. Stopping a parent is not inferred to stop its child.
