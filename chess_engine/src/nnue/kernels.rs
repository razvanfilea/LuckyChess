//! SIMD kernels for the feature transformer: accumulator updates fused with the
//! SCReLU output dot product.

use std::mem::MaybeUninit;

use super::{
    constants::*,
    network::{NNUE, SideAccumulator},
};
use fearless_simd::{Simd, i8x64, i16x32, i32x16, prelude::*};

const LANES: usize = 32; // i16x32::LEN
const REGS: usize = cfg_select! {
    target_feature = "avx512bw" => 4,
    _ => 2
};
const BLOCK: usize = REGS * LANES;

const _: () = assert!(HIDDEN_SIZE.is_multiple_of(BLOCK));
const _: () = assert!(
    REGS.is_multiple_of(2),
    "one i8x64 load widens into two registers"
);

type Block<S> = [i16x32<S>; REGS];

pub(super) struct Delta<const N: usize> {
    adds: [MaybeUninit<usize>; N],
    subs: [MaybeUninit<usize>; N],
    n_adds: usize,
    n_subs: usize,
}

impl<const N: usize> Delta<N> {
    #[inline(always)]
    pub(super) fn new() -> Self {
        Self {
            adds: [const { MaybeUninit::uninit() }; N],
            subs: [const { MaybeUninit::uninit() }; N],
            n_adds: 0,
            n_subs: 0,
        }
    }

    #[inline(always)]
    pub(super) fn add(&mut self, index: usize) {
        debug_assert!(self.n_adds < N);
        // SAFETY: callers never exceed N adds: a move adds at most 2 features, and a
        // Finny refresh at most 32 (one per piece). Checked by the debug_assert above.
        unsafe { self.adds.get_unchecked_mut(self.n_adds).write(index) };
        self.n_adds += 1;
    }

    #[inline(always)]
    pub(super) fn sub(&mut self, index: usize) {
        debug_assert!(self.n_subs < N);
        // SAFETY: as in `add`, at most 2 subs per move and 32 per Finny refresh.
        unsafe { self.subs.get_unchecked_mut(self.n_subs).write(index) };
        self.n_subs += 1;
    }

    /// The (adds, subs) written so far
    #[inline(always)]
    fn rows(&self) -> (&[usize], &[usize]) {
        // SAFETY: n_adds, n_subs <= N (see `add`, `sub`), and entries 0..n were
        // written by `add` / `sub`.
        unsafe {
            (
                self.adds.get_unchecked(..self.n_adds).assume_init_ref(),
                self.subs.get_unchecked(..self.n_subs).assume_init_ref(),
            )
        }
    }

    #[inline(always)]
    pub(super) fn inverted(self) -> Self {
        Self {
            adds: self.subs,
            subs: self.adds,
            n_adds: self.n_subs,
            n_subs: self.n_adds,
        }
    }
}

#[inline(always)]
fn blocks() -> impl Iterator<Item = usize> {
    (0..HIDDEN_SIZE).step_by(BLOCK)
}

/// The `k`th register of the block starting at `block`
#[inline(always)]
fn lanes(src: &[i16], block: usize, k: usize) -> &[i16] {
    &src[block + k * LANES..][..LANES]
}

#[inline(always)]
fn load<S: Simd>(simd: S, src: &[i16], block: usize) -> Block<S> {
    std::array::from_fn(|k| i16x32::from_slice(simd, lanes(src, block, k)))
}

#[inline(always)]
fn store<S: Simd>(regs: &Block<S>, dst: &mut [i16], block: usize) {
    for (k, v) in regs.iter().enumerate() {
        v.store_slice(&mut dst[block + k * LANES..][..LANES]);
    }
}

#[inline(always)]
fn feature_block<S: Simd>(simd: S, index: usize, bucket: usize, block: usize) -> Block<S> {
    let row = &NNUE.feature_weights(index, bucket)[block..][..BLOCK];
    let mut out = [i16x32::splat(simd, 0); REGS];

    for k in (0..REGS).step_by(2) {
        (out[k], out[k + 1]) =
            simd.widen_i8x64(i8x64::from_slice(simd, &row[k * LANES..][..2 * LANES]));
    }
    out
}

#[inline(always)]
fn updated<S: Simd>(
    simd: S,
    src: &[i16],
    (adds, subs): (&[usize], &[usize]),
    bucket: usize,
    block: usize,
) -> Block<S> {
    let mut acc = load(simd, src, block);
    for &add in adds {
        let w = feature_block(simd, add, bucket, block);
        for k in 0..REGS {
            acc[k] += w[k];
        }
    }
    for &sub in subs {
        let w = feature_block(simd, sub, bucket, block);
        for k in 0..REGS {
            acc[k] -= w[k];
        }
    }
    acc
}

#[inline(always)]
fn screlu<S: Simd>(simd: S, v: i16x32<S>, out_w: &[i16]) -> i32x16<S> {
    let clamped = v.clamp(i16x32::splat(simd, 0), i16x32::splat(simd, QA as i16));
    let w = i16x32::from_slice(simd, out_w);
    clamped.pairwise_dot_product(clamped * w)
}

#[inline(always)]
fn screlu_block<S: Simd>(simd: S, regs: &Block<S>, out_w: &[i16], block: usize) -> i32x16<S> {
    let mut sum = i32x16::splat(simd, 0);
    for (k, &v) in regs.iter().enumerate() {
        sum += screlu(simd, v, lanes(out_w, block, k));
    }
    sum
}

#[inline(always)]
pub(super) fn screlu_dot<S: Simd>(
    simd: S,
    acc: &SideAccumulator,
    out_w: &[i16; HIDDEN_SIZE],
) -> i32x16<S> {
    let mut sums = [i32x16::splat(simd, 0); REGS];
    for block in blocks() {
        let regs = load(simd, acc, block);
        for k in 0..REGS {
            sums[k] += screlu(simd, regs[k], lanes(out_w, block, k));
        }
    }
    sums[1..].iter().fold(sums[0], |a, &s| a + s)
}

#[inline(always)]
pub(super) fn apply_delta_copy<S: Simd, const N: usize>(
    simd: S,
    src: &SideAccumulator,
    dst: &mut SideAccumulator,
    delta: &Delta<N>,
    bucket: usize,
) {
    let rows = delta.rows();
    for block in blocks() {
        store(&updated(simd, src, rows, bucket, block), dst, block);
    }
}

#[inline(always)]
pub(super) fn apply_delta_screlu_dot<S: Simd, const N: usize>(
    simd: S,
    src: &SideAccumulator,
    dst: &mut SideAccumulator,
    delta: &Delta<N>,
    bucket: usize,
    out_w: &[i16; HIDDEN_SIZE],
) -> i32x16<S> {
    let rows = delta.rows();
    let mut sum = i32x16::splat(simd, 0);
    for block in blocks() {
        let regs = updated(simd, src, rows, bucket, block);
        store(&regs, dst, block);
        sum += screlu_block(simd, &regs, out_w, block);
    }
    sum
}

#[inline(always)]
pub(super) fn apply_delta_in_place_screlu_dot<S: Simd, const N: usize>(
    simd: S,
    acc: &mut SideAccumulator,
    copy: &mut SideAccumulator,
    delta: &Delta<N>,
    bucket: usize,
    out_w: &[i16; HIDDEN_SIZE],
) -> i32x16<S> {
    let rows = delta.rows();
    let mut sum = i32x16::splat(simd, 0);
    for block in blocks() {
        let regs = updated(simd, acc, rows, bucket, block);
        store(&regs, acc, block);
        store(&regs, copy, block);
        sum += screlu_block(simd, &regs, out_w, block);
    }
    sum
}
