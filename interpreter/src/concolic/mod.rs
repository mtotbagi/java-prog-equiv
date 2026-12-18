mod multi_threaded;
pub use multi_threaded::*;
mod simple;
pub use simple::*;
use z3::{
    Model, Params, Solver, Sort,
    ast::{BV, Float, RoundingMode},
};

use crate::{Class, ExeResult, Heap, Method, StackValue};

pub type Input = (Vec<StackValue>, Heap);
pub type Run = (Input, Vec<z3::ast::Bool>, ExeResult);

const SOLVER_TIMEOUT_MS: u32 = 100;

pub trait ConcolicPathsIter: Iterator<Item = Run> {
    type Args: Clone;
    fn new(class: Class, method: &Method, args: Self::Args) -> Self;
    fn solver_unknown(&self) -> bool;
    fn had_didnotfinish(&self) -> bool;
    fn had_unimplemented(&self) -> bool;
}

pub fn new_solver() -> Solver {
    let solver = Solver::new_for_logic("QF_FPBV").unwrap();
    let mut params = Params::new();
    params.set_u32("timeout", SOLVER_TIMEOUT_MS);
    solver.set_params(&params);
    solver
}

/// The same input, but with the values the model assigns to the symbolic variables.
pub fn input_from_model(model: &Model, input_shape: &Input) -> Input {
    let values = input_shape
        .0
        .iter()
        .map(|value| match value {
            StackValue::Int(old, bv) => {
                let solved = eval_bits(model, bv).map_or(*old, |bits| bits as u32 as i32);
                StackValue::Int(solved, bv.clone())
            }
            StackValue::Long(old, bv) => {
                let solved = eval_bits(model, bv).map_or(*old, |bits| bits as i64);
                StackValue::Long(solved, bv.clone())
            }
            StackValue::Float(old, f) => {
                // Widening f32 -> f64 is exact, so is the cast back.
                let solved = eval_double(model, &widen_to_double(f)).map_or(*old, |d| d as f32);
                StackValue::Float(solved, f.clone())
            }
            StackValue::Double(old, f) => {
                let solved = eval_double(model, f).unwrap_or(*old);
                StackValue::Double(solved, f.clone())
            }
            other => other.clone(),
        })
        .collect();
    (values, input_shape.1.clone())
}

/// Value of a bitvector in the model, as unsigned bits.
fn eval_bits(model: &Model, bv: &BV) -> Option<u64> {
    model.eval(bv, false)?.as_u64()
}

/// Value of a double-sorted floating point term in the model.
fn eval_double(model: &Model, f: &Float) -> Option<f64> {
    Some(model.eval(f, false)?.as_f64())
}

/// Exact conversion of a single precision term to double precision.
/// Needed because z3's numeral -> double conversion flushes single precision
/// subnormals to zero.
fn widen_to_double(f: &Float) -> Float {
    f.to_fp_with_rounding_mode(&RoundingMode::round_nearest_ties_to_even(), &Sort::double())
}
