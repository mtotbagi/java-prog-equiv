use std::{cmp::Ordering, collections::BinaryHeap, time::Instant};

use crate::{
    ConcolicPathsIter, Input,
    InterpError::{DidNotFinish, InvalidStateReached, TooLargeArray, Unimplemented},
    Interpreter, Method, PathConstraint, Run, combine, input_from_model, instruction_weights,
    new_solver,
};

pub struct SimpleConcolic {
    queue: BinaryHeap<Queued>,
    interpreter: Interpreter,
    method: Method,
    default_step_bound: u32,
    deadline: Instant,
    default_input: Input,
    had_didnotfinish: bool,
    had_solver_unkown: bool,
    had_unimplemented: bool,
}

impl SimpleConcolic {
    fn work(&mut self, item: WorkItem) -> Option<Run> {
        match item {
            WorkItem::Basic(input, depth) => {
                let (path, result) = self.interpreter.interpret(
                    &self.method,
                    input.clone(),
                    self.default_step_bound,
                );

                let res = match result {
                    Ok(res) => Some((input, path.iter().map(|(b, _)| b.clone()).collect(), res)),
                    Err(DidNotFinish) | Err(TooLargeArray) => {
                        self.had_didnotfinish = true;
                        None
                    }
                    Err(Unimplemented) => {
                        self.had_unimplemented = true;
                        return None;
                    }
                    Err(InvalidStateReached) => panic!(),
                };
                for i in depth..path.len() {
                    let mut new_path = path[..i].to_vec();
                    new_path.push((path[i].0.not(), path[i].1));
                    let item = WorkItem::Solve(new_path);
                    self.queue.push(Queued {
                        weight: item.weight(),
                        item,
                    });
                }

                res
            }
            WorkItem::Solve(path) => {
                let solver = new_solver();
                for (constraint, _) in &path {
                    solver.assert(constraint);
                }

                let model = match solver.check() {
                    z3::SatResult::Unsat => return None,
                    z3::SatResult::Unknown => {
                        self.had_solver_unkown = true;
                        return None;
                    }
                    z3::SatResult::Sat => solver.get_model().unwrap(),
                };
                let item =
                    WorkItem::Basic(input_from_model(&model, &self.default_input), path.len());
                self.queue.push(Queued {
                    weight: item.weight(),
                    item,
                });

                None
            }
        }
    }
}

impl Iterator for SimpleConcolic {
    type Item = Run;

    fn next(&mut self) -> Option<Self::Item> {
        while let Some(Queued { item, .. }) = self.queue.pop()
            && self.deadline > Instant::now()
        {
            if let Some(run) = self.work(item) {
                return Some(run);
            }
        }
        None
    }
}

impl ConcolicPathsIter for SimpleConcolic {
    type Args = (u32, Instant);

    fn new(class: crate::Class, method: &crate::Method, args: Self::Args) -> Self {
        let weights = combine(instruction_weights(&class, method), &class);
        let interpreter = Interpreter::new_with_cfgs(class, weights);
        let mut queue = BinaryHeap::new();
        let default_input = interpreter.initial_input(method);
        let item = WorkItem::Basic(default_input.clone(), 0);
        queue.push(Queued {
            weight: item.weight(),
            item,
        });
        Self {
            queue,
            interpreter,
            method: method.clone(),
            default_step_bound: args.0,
            deadline: args.1,
            default_input,
            had_didnotfinish: false,
            had_solver_unkown: false,
            had_unimplemented: false,
        }
    }

    fn solver_unknown(&self) -> bool {
        self.had_solver_unkown
    }

    fn had_didnotfinish(&self) -> bool {
        self.had_didnotfinish
    }

    fn had_unimplemented(&self) -> bool {
        self.had_unimplemented
    }
}

enum WorkItem {
    Basic(Input, usize),
    Solve(Vec<PathConstraint>),
}

impl WorkItem {
    fn weight(&self) -> u64 {
        match self {
            WorkItem::Basic(_, _) => u64::MAX,
            WorkItem::Solve(path) => u64::MAX - path.len() as u64 - path.last().unwrap().1 as u64,
        }
    }
}

/// A work item waiting in the queue. The highest `weight` is explored first.
struct Queued {
    weight: u64,
    item: WorkItem,
}

impl PartialEq for Queued {
    fn eq(&self, other: &Self) -> bool {
        self.weight == other.weight
    }
}

impl Eq for Queued {}

impl PartialOrd for Queued {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Queued {
    fn cmp(&self, other: &Self) -> Ordering {
        self.weight.cmp(&other.weight)
    }
}
