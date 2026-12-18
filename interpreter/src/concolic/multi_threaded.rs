//! Implements a concolic executor as an iterator returning the possible paths a Java program can take.
//! Some paths (which cannot be solved by z3) will be discarded
//!
//! Internally uses rayon threadpool to preemtively compute items which returned by the iterator when needed
//!
//! As z3 is not thread-safe, no symbolic data is being passed between threads,
//! they are recomputed (cheaply) by interpreting the input they were generated from the first time.
use std::{
    cmp::Ordering,
    collections::BinaryHeap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread::{self, JoinHandle},
    time::Instant,
};

use z3::{
    SatResult,
    ast::Bool,
};

use crate::{concolic::SOLVER_TIMEOUT_MS, *};
use arithmetic::{COST_UNIT, combine};
use cfg::instruction_weights;

/// Runs one method of a class, shared by the explorer and the iterator.
#[derive(Clone)]
struct Runner {
    interpreter: Interpreter,
    method: Method,
    step_count: u32,
}

impl Runner {
    fn run(&self, input: Input) -> (Vec<PathConstraint>, Result<ExeResult, InterpError>) {
        self.interpreter
            .interpret(&self.method, input, self.step_count)
    }

    fn initial_input(&self) -> Input {
        self.interpreter.initial_input(&self.method)
    }
}

/// The concrete part of an input value
/// it holds no z3 terms, can be sent between threads.
#[derive(Clone, Debug)]
enum ConcreteArg {
    Int(i32),
    Long(i64),
    Float(f32),
    Double(f64),
    /// Special case for the `this` argument on non-static method in java.
    /// We cannot handle other types of reference inputs in the entry method
    Ref,
}

type ConcreteInput = Vec<ConcreteArg>;

fn to_concrete((args, _): &Input) -> ConcreteInput {
    args.iter()
        .map(|value| match value {
            StackValue::Int(v, _) => ConcreteArg::Int(*v),
            StackValue::Long(v, _) => ConcreteArg::Long(*v),
            StackValue::Float(v, _) => ConcreteArg::Float(*v),
            StackValue::Double(v, _) => ConcreteArg::Double(*v),
            StackValue::Ref(..) => ConcreteArg::Ref,
        })
        .collect()
}

fn from_concrete(initial: &Input, concrete: &ConcreteInput) -> Input {
    let args = initial
        .0
        .iter()
        .zip(concrete)
        .map(|(value, c)| match (value, c) {
            (StackValue::Int(_, bv), ConcreteArg::Int(v)) => StackValue::Int(*v, bv.clone()),
            (StackValue::Long(_, bv), ConcreteArg::Long(v)) => StackValue::Long(*v, bv.clone()),
            (StackValue::Float(_, f), ConcreteArg::Float(v)) => StackValue::Float(*v, f.clone()),
            (StackValue::Double(_, f), ConcreteArg::Double(v)) => StackValue::Double(*v, f.clone()),
            (other, _) => other.clone(),
        })
        .collect();
    (args, initial.1.clone())
}

struct WorkItem {
    input: ConcreteInput,
    flip_idx: Option<usize>,
    solver_timeout: u32,
    step_count: u32,
    depth: u32,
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

/// Explores the paths on a rayon pool, sending the input found for each one.
struct Explorer {
    runner: Runner,
    deadline: Instant,
    /// Set when the consumer is gone.
    stop: Arc<AtomicBool>,
    /// Set when the solver returned unknown.
    tx: Sender<ConcreteInput>,
    /// The items waiting to be explored, by priority.
    queue: Mutex<BinaryHeap<Queued>>,
}

impl Explorer {
    /// Queues `item`, and spawns a task to explore the highest priority queued item.
    ///
    /// Every push spawns exactly one task and every task pops exactly one item,
    /// so a task never finds the queue empty, and the scope ends when the queue does.
    fn push<'s>(&'s self, scope: &rayon::Scope<'s>, weight: u64, item: WorkItem) {
        self.queue.lock().unwrap().push(Queued { weight, item });
        scope.spawn(move |s| {
            let next = self.queue.lock().unwrap().pop().unwrap();
            self.visit(s, next.item);
        });
    }

    /// Explores `item`, and queues the paths found from it.
    fn visit<'s>(&'s self, scope: &rayon::Scope<'s>, item: WorkItem) {
        // If deadline has passed or the iterator has been dropped
        if self.stop.load(Relaxed) || Instant::now() >= self.deadline {
            return;
        }
        let (input, children) = self.explore(item);
        for (weight, child) in children {
            self.push(scope, weight, child);
        }
        let Some(input) = input else {
            return;
        };
        if self.tx.send(input).is_err() {
            self.stop.store(true, Relaxed);
        }
    }

    /// Priority of flipping condition `index` of `path`: higher is explored first.
    fn weight(&self, path: &[(Bool, u32)], item: &WorkItem) -> u64 {
        let index = path.len() - 1;
        let weight = u32::MAX - (index as u32 + 1) * COST_UNIT - path[index].1;
        (weight * (item.step_count / 1000 + item.solver_timeout / 10)) as u64
    }

    /// Returns the input on the path `item` describes, and the weighted paths to explore
    /// from it, or `None` if no input follows that path.
    fn explore(&self, mut item: WorkItem) -> (Option<ConcreteInput>, Vec<(u64, WorkItem)>) {
        let input = from_concrete(&self.runner.initial_input(), &item.input);
        let (input, depth) = match item.flip_idx {
            None => (input, item.depth as usize),
            Some(index) => {
                let parent = input;
                let (path, _) = self.runner.run(parent.clone());
                let solver = new_solver();
                for (c, _) in &path[..index] {
                    solver.assert(c);
                }
                solver.assert(path[index].0.not());
                let model = match solver.check() {
                    SatResult::Sat => solver.get_model().unwrap(),
                    SatResult::Unknown => {
                        item.solver_timeout *= 5;
                        return (None, vec![(self.weight(&path, &item), item)]);
                    }
                    SatResult::Unsat => return (None, vec![]),
                };
                (input_from_model(&model, &parent), index + 1)
            }
        };
        let (path, res) = self.runner.run(input.clone());
        let input = to_concrete(&input);
        let mut children: Vec<(u64, WorkItem)> = (depth..path.len())
            .rev()
            .map(|index| {
                let child = WorkItem {
                    input: input.clone(),
                    flip_idx: Some(index),
                    // Potentially we should start with the default again
                    solver_timeout: item.solver_timeout,
                    step_count: item.step_count,
                    depth: index as u32,
                };
                (self.weight(&path[..=index], &child), child)
            })
            .collect();
        if let Err(InterpError::DidNotFinish) = res {
            item.depth = path.len() as u32;
            item.step_count *= 5;
            children.push((self.weight(&path, &item), item));
            (None, children)
        } else {
            (Some(input), children)
        }
    }
}

pub struct MultiThreadedConcolic {
    /// Inputs found by the workers.
    rx: Receiver<ConcreteInput>,
    /// The initial input, with the symbolic terms of the consumer's thread.
    initial_input: Input,
    runner: Runner,
    deadline: Instant,
    stop: Arc<AtomicBool>,
    /// Set when the solver returned unknown, so some paths may have been missed.
    unknown: Arc<AtomicBool>,
    /// The thread running the explorer's pool.
    producer: Option<JoinHandle<()>>,
    had_didnotfinish: bool,
    had_unknown: bool,
}

impl ConcolicPathsIter for MultiThreadedConcolic {
    type Args = (u32, Instant, usize);
    fn new(class: Class, method: &Method, args: Self::Args) -> Self {
        let (step_count, deadline, workers) = args;
        let weights = combine(instruction_weights(&class, method), &class);
        let runner = Runner {
            interpreter: Interpreter::new_with_cfgs(class, weights),
            method: method.clone(),
            step_count,
        };
        let initial_input = runner.initial_input();
        let stop = Arc::new(AtomicBool::new(false));
        let unknown = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let explorer = Explorer {
            runner: runner.clone(),
            deadline,
            stop: stop.clone(),
            tx,
            queue: Mutex::default(),
        };
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(workers.max(1))
            .build()
            .unwrap();
        let root = WorkItem {
            input: to_concrete(&initial_input),
            flip_idx: None,
            solver_timeout: SOLVER_TIMEOUT_MS,
            step_count,
            depth: 0,
        };
        let producer = thread::spawn(move || pool.scope(|s| explorer.push(s, 0, root)));
        MultiThreadedConcolic {
            rx,
            initial_input,
            runner,
            deadline,
            stop,
            unknown,
            producer: Some(producer),
            had_didnotfinish: false,
            had_unknown: false,
        }
    }
    /// Whether the solver returned unknown at any point so far,
    /// meaning some paths may not have been explored.
    fn solver_unknown(&self) -> bool {
        self.unknown.load(Relaxed)
    }

    fn had_didnotfinish(&self) -> bool {
        self.had_didnotfinish
    }

    fn had_unimplemented(&self) -> bool {
        self.had_unknown
    }
}

impl Iterator for MultiThreadedConcolic {
    type Item = Run;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let timeout = self.deadline.saturating_duration_since(Instant::now());
            let concrete = match self.rx.recv_timeout(timeout) {
                Ok(concrete) => concrete,
                Err(RecvTimeoutError::Timeout) => return None,
                Err(RecvTimeoutError::Disconnected) => {
                    // The explorer is done: either all paths are explored, or a task panicked.
                    if let Some(producer) = self.producer.take()
                        && let Err(panic) = producer.join()
                    {
                        std::panic::resume_unwind(panic);
                    }
                    return None;
                }
            };
            let input = from_concrete(&self.initial_input, &concrete);
            let (path, result) = self.runner.run(input.clone());
            let result = match result {
                Ok(o) => o,
                // TODO what to do with these cases?
                Err(InterpError::TooLargeArray) => continue,
                Err(InterpError::DidNotFinish) => {
                    self.had_didnotfinish = true;
                    continue;
                }
                Err(_) => {
                    self.had_unknown = true;
                    continue;
                }
            };
            let path = path.into_iter().map(|(c, _)| c).collect();
            return Some((input, path, result));
        }
    }
}

impl Drop for MultiThreadedConcolic {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
    }
}
