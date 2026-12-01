//! An exact, order-free sum of `Decimal` terms.

use rust_decimal::Decimal;

/// An exact, order-free sum of `Decimal` terms.
///
/// `Decimal` addition is neither associative at its 96-bit mantissa (a term
/// below the running sum's precision is rounded away) nor at its range
/// boundary (a saturating fold of `MAX`, `1`, `-MAX` gives zero where the
/// exact sum is one), so a fold over a `HashMap` gives a different answer per
/// iteration order, and the ledger's rows, balances and order groups sit in
/// maps whose order differs per launch. This accumulates every term exactly
/// instead, and the one rounding step is the final conversion, so the answer
/// depends on the set of terms and never on the order they arrived in.
///
/// Every ledger fold over a hash container goes through this type and
/// converts once. What it does not promise is exactness across two separate
/// conversions: a caller that converts, stores and later adds the stored
/// value again is back to `Decimal` arithmetic for that step, which is
/// deterministic but may round or clip. A clipped conversion is the ledger's
/// saturation regime and is reported through `to_decimal_clamped`'s flag so
/// the caller can warn, as every clamped ledger helper does.
///
/// The value is `hi * 2^96 + lo + frac / 10^28`, with `lo` normalized into
/// `[0, 2^96)` and `frac` into `[0, 10^28)` after every term. A term splits
/// into its integer part (below `2^96`) and its fraction lifted to scale 28
/// (below `10^28`), so every intermediate fits an `i128` with room to spare,
/// and `hi` moves by at most one per term: it cannot leave the `i64` range
/// before the ledger holds more terms than an address space can index.
/// With both lower limbs nonnegative, the sum is negative exactly when `hi`
/// is.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct ExactSum {
    hi: i64,
    lo: i128,
    frac: i128,
}

impl ExactSum {
    const FRAC_ONE: i128 = 10_i128.pow(28);
    const LO_RADIX: i128 = 1_i128 << 96;

    /// A sum seeded with one term.
    pub(crate) fn from_term(term: Decimal) -> Self {
        let mut sum = Self::default();
        sum.add(term);
        sum
    }

    pub(crate) fn add(&mut self, term: Decimal) {
        let scale = term.scale();
        let unit = 10_i128.pow(scale);
        let mantissa = term.mantissa();
        self.frac += (mantissa % unit) * 10_i128.pow(28 - scale);
        self.lo += mantissa / unit + self.frac.div_euclid(Self::FRAC_ONE);
        self.frac = self.frac.rem_euclid(Self::FRAC_ONE);
        let carry = self.lo.div_euclid(Self::LO_RADIX);
        self.lo = self.lo.rem_euclid(Self::LO_RADIX);
        self.hi += i64::try_from(carry).expect("one term carries at most one limb");
    }

    pub(crate) fn sub(&mut self, term: Decimal) {
        self.add(-term);
    }

    pub(crate) fn is_zero(&self) -> bool {
        self.hi == 0 && self.lo == 0 && self.frac == 0
    }

    pub(crate) fn is_negative(&self) -> bool {
        self.hi < 0
    }

    /// The sum as a `Decimal`, rounded once, or `None` when it lies outside
    /// the type's range.
    ///
    /// Deterministic because the limbs are: the one rounding step is a single
    /// `checked_add` of an integer and a scale-28 fraction, both canonical.
    pub(crate) fn to_decimal_checked(self) -> Option<Decimal> {
        let decimal = |int: i128, frac: i128| {
            Decimal::try_from_i128_with_scale(int, 0)
                .ok()
                .and_then(|int| int.checked_add(Decimal::from_i128_with_scale(frac, 28)))
        };
        match self.hi {
            0 => decimal(self.lo, self.frac),
            -1 => {
                // Negate into a positive magnitude, borrowing across the
                // fraction, so `-0.1` and values just inside `Decimal::MIN`
                // convert rather than clamp.
                let (int, frac) = if self.frac == 0 {
                    (Self::LO_RADIX - self.lo, 0)
                } else {
                    (Self::LO_RADIX - self.lo - 1, Self::FRAC_ONE - self.frac)
                };
                decimal(int, frac).map(|magnitude| -magnitude)
            }
            _ => None,
        }
    }

    /// The sum as a `Decimal`, clamped to its range toward the sum's sign,
    /// setting `clipped` when it had to be.
    pub(crate) fn to_decimal_clamped(self, clipped: &mut bool) -> Decimal {
        self.to_decimal_checked().unwrap_or_else(|| {
            *clipped = true;
            if self.is_negative() {
                Decimal::MIN
            } else {
                Decimal::MAX
            }
        })
    }

    /// As `to_decimal_clamped`, for a reader that reports the clip by other
    /// means or whose callers already warn for the inputs.
    pub(crate) fn to_decimal_saturating(self) -> Decimal {
        self.to_decimal_clamped(&mut false)
    }
}

impl FromIterator<Decimal> for ExactSum {
    fn from_iter<I: IntoIterator<Item = Decimal>>(terms: I) -> Self {
        let mut sum = Self::default();
        for term in terms {
            sum.add(term);
        }
        sum
    }
}
