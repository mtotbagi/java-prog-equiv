// Arithmetic-risk analysis
// Set the environment variable `EQ_NO_RISK` to switch the analysis off, to compare runs.

use crate::{
    cfg::CFGsWeightsCoeffs,
    instruction::{Access, BitOp, Instruction, Op},
    java_class::Class,
    java_types::{SimpleRef, SimpleType, StackType},
};

/// Cost of one back-edge, and of one level of depth in the path, when the explorer picks
/// the next branch to flip. Lower total cost is explored first.
pub const COST_UNIT: u32 = 4;
/// Cost saved for every risky instruction that can still execute after a branch target.
const RISK_STEP: u32 = 2;
/// Risky instructions counted per node. The count saturates here.
const MAX_RISK_OPS: u32 = 3;
/// Whether integer `+` and `-` count as risky. Off by default: almost every loop has them.
const COUNT_ADD_SUB: bool = false;

/// Whether the analysis is on (it is unless `EQ_NO_RISK` is set).
fn enabled() -> bool {
    std::env::var_os("EQ_NO_RISK").is_none()
}

pub fn combine(
    weights_coeffs: Option<CFGsWeightsCoeffs>,
    class: &Class,
) -> Option<CFGsWeightsCoeffs> {
    let weights_coeffs = weights_coeffs?;
    let risk = if enabled() {
        risk_levels(class)
    } else {
        weights_coeffs
            .iter()
            .map(|m| vec![MAX_RISK_OPS; m.as_ref().map_or(0, Vec::len)])
            .collect()
    };
    Some(
        weights_coeffs
            .into_iter()
            .zip(risk)
            .map(|(method, risk)| {
                method.map(|backedges_coeffs| {
                    backedges_coeffs
                        .iter()
                        .enumerate()
                        .map(|(offset, (b, coeff))| {
                            (cost(*b, risk.get(offset).copied().unwrap_or(0)), *coeff)
                        })
                        .collect()
                })
            })
            .collect(),
    )
}

fn cost(backedges: u32, risk: u32) -> u32 {
    backedges
        .saturating_mul(COST_UNIT)
        .saturating_add((MAX_RISK_OPS - risk.min(MAX_RISK_OPS)) * RISK_STEP)
}

pub fn risk_levels(class: &Class) -> Vec<Vec<u32>> {
    let mut analysis = Analysis {
        class,
        done: vec![None; class.methods.len()],
        visiting: vec![false; class.methods.len()],
    };
    (0..class.methods.len())
        .map(|m| {
            analysis.entry_risk(m);
            analysis.done[m].clone().unwrap()
        })
        .collect()
}

struct Analysis<'a> {
    class: &'a Class,
    /// The finished result of each method.
    done: Vec<Option<Vec<u32>>>,
    /// Methods being analysed, to cut recursion.
    visiting: Vec<bool>,
}

impl Analysis<'_> {
    /// A method that is already being analysed (recursion) counts as risk free.
    fn entry_risk(&mut self, m: usize) -> u32 {
        if self.done[m].is_none() {
            if self.visiting[m] {
                return 0;
            }
            self.visiting[m] = true;
            let risk = self.analyse(m);
            self.visiting[m] = false;
            self.done[m] = Some(risk);
        }
        self.done[m].as_ref().unwrap()[0]
    }

    fn analyse(&mut self, m: usize) -> Vec<u32> {
        let class = self.class;
        let method = &class.methods[m];
        let own: Vec<u32> = method
            .instructions
            .iter()
            .map(|instruction| {
                let callee = match instruction {
                    Instruction::Invoke {
                        method_id,
                        simple_ref: SimpleRef::Class { name },
                        ..
                    } if *name == class.name && *method_id != method.id => class
                        .methods
                        .iter()
                        .position(|other| other.id == *method_id)
                        .map_or(0, |callee| self.entry_risk(callee)),
                    _ => 0,
                };
                instruction_risk(instruction) + callee
            })
            .collect();
        let successors: Vec<Vec<usize>> = method
            .instructions
            .iter()
            .enumerate()
            .map(|(offset, instruction)| successors(offset, instruction))
            .collect();
        accumulate(&own, &successors)
    }
}

/// The instructions that can execute right after `instruction` at `offset`.
fn successors(offset: usize, instruction: &Instruction) -> Vec<usize> {
    match instruction {
        Instruction::Ifz { target, .. } | Instruction::If { target, .. } => {
            vec![offset + 1, *target as usize]
        }
        Instruction::Goto { target } => vec![*target as usize],
        Instruction::Return { .. } | Instruction::Throw => vec![],
        _ => vec![offset + 1],
    }
}

fn accumulate(own: &[u32], successors: &[Vec<usize>]) -> Vec<u32> {
    let n = own.len();
    let mut risk = vec![0; n + 1];
    for offset in (0..n).rev() {
        let reach = successors[offset]
            .iter()
            .filter(|&&next| next > offset && next <= n)
            .map(|&next| risk[next])
            .max()
            .unwrap_or(0);
        risk[offset] = (own[offset] + reach).min(MAX_RISK_OPS);
    }
    risk
}

/// 1 if `instruction` can silently change the meaning of a refactoring: integer overflow,
/// division by zero, shifts, narrowing casts, NaN comparisons and partial `Math` functions.
fn instruction_risk(instruction: &Instruction) -> u32 {
    let risky = match instruction {
        Instruction::Binary {
            op,
            ty: StackType::Int | StackType::Long,
        } => {
            matches!(op, Op::Mul | Op::Div | Op::Rem)
                || (COUNT_ADD_SUB && matches!(op, Op::Add | Op::Sub))
        }
        Instruction::Neg { ty } => matches!(ty, StackType::Int | StackType::Long),
        Instruction::BitOpr { op } => matches!(op, BitOp::Shl | BitOp::Shr | BitOp::Ushr),
        Instruction::CompareFloat { .. } => true,
        Instruction::Cast { from, to } => matches!(
            (from, to),
            (
                StackType::Float | StackType::Double,
                SimpleType::Int
                    | SimpleType::Long
                    | SimpleType::Byte
                    | SimpleType::Short
                    | SimpleType::Char
            ) | (
                StackType::Long,
                SimpleType::Int | SimpleType::Byte | SimpleType::Short | SimpleType::Char
            ) | (
                StackType::Int,
                SimpleType::Byte | SimpleType::Short | SimpleType::Char
            )
        ),
        Instruction::Invoke {
            access: Access::Static,
            method_id,
            simple_ref: SimpleRef::Class { name },
        } => {
            name == "java/lang/Math"
                && ["abs", "sqrt", "log", "pow", "exp"].contains(&method_id.name.as_str())
        }
        _ => false,
    };
    u32::from(risky)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn risk_follows_the_riskier_branch() {
        // 0: if -> 1 or 3, 1: risky, 2: goto 4, 3: plain, 4: return
        let own = [0, 1, 0, 0, 0];
        let succ = [vec![1, 3], vec![2], vec![4], vec![4], vec![]];
        let risk = accumulate(&own, &succ);
        assert_eq!(risk, vec![1, 1, 0, 0, 0, 0]);
        assert!(cost(0, risk[1]) < cost(0, risk[3]));
    }

    #[test]
    fn risk_saturates_and_ignores_back_edges() {
        // 0..=3 risky, 4: loop back to 0 or exit
        let own = [1, 1, 1, 1, 0];
        let succ = [vec![1], vec![2], vec![3], vec![4], vec![0, 5]];
        let risk = accumulate(&own, &succ);
        assert_eq!(risk[0], MAX_RISK_OPS);
        assert_eq!(risk[4], 0);
    }

    #[test]
    fn no_risk_keeps_the_backedge_order() {
        assert!(cost(1, 0) < cost(2, 0));
        assert_eq!(cost(3, MAX_RISK_OPS), 3 * COST_UNIT);
        assert!(cost(1, 3) < cost(1, 0));
        assert_eq!(cost(0, 0), cost(0, 0));
        assert!(cost(1, MAX_RISK_OPS) < cost(1, 0));
    }
}
