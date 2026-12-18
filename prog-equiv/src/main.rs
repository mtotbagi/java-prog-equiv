use std::{
    collections::HashSet,
    fs::File,
    io::BufReader,
    path::Path,
    time::{Duration, Instant},
};

use clap::{Parser, ValueEnum};
use eqbench::{
    case::CaseId,
    desc::{DESC_FILE, Desc},
};
use interpreter::{
    Class, ConcolicPathsIter, ExeResult, FromJson, Input,
    InterpError::{self, Unimplemented},
    Interpreter, Method, MultiThreadedConcolic, Run, SimpleConcolic, input_from_model,
};
use z3::{
    DeclKind, SatResult, Solver,
    ast::{Ast, Bool},
};

/// Decides whether two versions of a Java method are equivalent.
/// Prints `eq`, `neq` or `unknown`.
#[derive(Parser, Debug)]
#[command(version)]
struct Args {
    /// Directory (or JSON file) of the old version
    old: String,
    /// Directory (or JSON file) of the new version
    new: String,
    /// Method to compare (as passed by `eqbench analyse`); the case's
    /// `J-Desc.json` decides the method actually compared
    method: String,
    /// Time budget in seconds
    #[arg(long, env = "EQBENCH_TIMEOUT", default_value_t = 10)]
    timeout: u64,
    /// Maximum number of interpreter steps per run
    #[arg(long, default_value_t = 1000)]
    step_bound: u32,
    /// Whether report `eq` only when programs are truly equivalent,
    /// or also when they are probably equivalent
    #[arg(long, value_enum, default_value_t = Strictness::Relaxed)]
    strictness: Strictness,
    /// Which concolic executor to use
    #[arg(long, value_enum, default_value_t = ConcolicType::MultiThreaded)]
    executor: ConcolicType,
}

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
enum Strictness {
    /// Print `eq` only when proven within the step-bound
    Strict,
    /// Also print `eq` when no difference was found, without a proof
    Relaxed,
}

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
enum ConcolicType {
    MultiThreaded,
    Simple,
}

fn main() {
    let args = Args::parse();
    let deadline = deadline(Duration::from_secs(args.timeout));

    // Panics in the explorer's worker threads are resumed on this thread.
    let verdict = run(&args, deadline);
    match verdict {
        Verdict::Eq => println!("eq"),
        Verdict::EqInBound => println!("eq"),
        Verdict::ProbablyEq if args.strictness == Strictness::Relaxed => println!("eq"),
        Verdict::ProbablyEq => println!("unknown"),
        Verdict::Unknown => println!("unknown"),
        Verdict::Neq(_) => println!("neq"),
    }
}

fn run(args: &Args, deadline: Instant) -> Verdict {
    let (Ok(class_old), Ok(class_new)) = (
        class_from_path(&args.old, "oldV"),
        class_from_path(&args.new, "newV"),
    ) else {
        return Verdict::Unknown;
    };

    let desc = case_desc(&args.old);
    // `program name` is `<class>.<entry>` when the changed method (`method name`)
    // is only called through an entry point, e.g. CLEVER's `Sub.main` calling `foo`:
    // there only the entry point is equivalent, so that is what is compared.
    let name = match desc.program.split_once('.') {
        Some((_, entry))
            if class_old.get_method(entry).is_some() && class_new.get_method(entry).is_some() =>
        {
            entry.to_string()
        }
        _ => desc.method,
    };
    for (class, dir) in [(&class_old, &args.old), (&class_new, &args.new)] {
        if class.get_method(&name).is_none() {
            eprintln!("method `{name}` not found in {dir}");
            std::process::exit(1);
        }
    }
    let method = class_old.get_method(&name).unwrap().clone();
    match args.executor {
        ConcolicType::MultiThreaded => {
            let args_concolic = (args.step_bound, deadline, DEFAULT_WORKERS);
            are_equiv::<MultiThreadedConcolic>(
                args_concolic,
                class_old,
                class_new,
                &method,
                args.step_bound,
                deadline,
            )
        }
        ConcolicType::Simple => {
            let args_concolic = (args.step_bound, deadline);
            are_equiv::<SimpleConcolic>(
                args_concolic,
                class_old,
                class_new,
                &method,
                args.step_bound,
                deadline,
            )
        }
    }
}

/// Time kept back from the budget to print the answer before being killed.
const TIMEOUT_MARGIN: Duration = Duration::from_secs(1);

/// When to stop searching: `timeout` (from `--timeout` or `EQBENCH_TIMEOUT`)
/// minus a margin.
fn deadline(timeout: Duration) -> Instant {
    let start = Instant::now();
    let budget = timeout.saturating_sub(TIMEOUT_MARGIN).max(timeout / 2);
    start + budget
}

/// Description of the case, read from its `J-Desc.json`.
///
/// `version_dir` is a directory given by `eqbench analyse`,
/// `target/eqbench/decompiled/<bench>-<prog>-<Eq|Neq>/<old|new>`, whose parent
/// names the case, described by
/// `eqbench/src_data/benchmarks/<bench>/<prog>/<Eq|Neq>/J-Desc.json`.
fn case_desc(version_dir: &str) -> Desc {
    let fail = |msg: String| -> ! {
        eprintln!("{msg}");
        std::process::exit(2);
    };
    let path = Path::new(version_dir);
    let id: CaseId = path
        .canonicalize()
        .ok()
        .and_then(|p| p.parent()?.file_name()?.to_str()?.parse().ok())
        .unwrap_or_else(|| {
            fail(format!(
                "{version_dir}: expected .../<bench>-<prog>-<Eq|Neq>/<old|new>"
            ))
        });
    let desc_file = eqbench::dataset_dir()
        .join(&id.bench)
        .join(&id.prog)
        .join(id.kind.as_str())
        .join(DESC_FILE);
    match Desc::load(&desc_file) {
        Ok(desc) => desc,
        Err(e) => fail(format!("{e:#}")),
    }
}

/// Loads a class from a JSON file, or from a directory (as given by `eqbench analyse`):
/// `<dir>/<main>.json`, or the only JSON file in the directory.
fn class_from_path(path: &str, main: &str) -> Result<Class, ()> {
    let path = Path::new(path);
    let file_path = if path.is_dir() {
        let jsons: Vec<_> = std::fs::read_dir(path)
            .map_err(|_| ())?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|e| e == "json"))
            .collect();
        let main_file = path.join(format!("{main}.json"));
        match jsons.as_slice() {
            [_] if main_file.is_file() => main_file,
            [only] => only.clone(),
            _ => return Err(()),
        }
    } else {
        path.to_path_buf()
    };
    let file = File::open(&file_path).map_err(|_| ())?;
    let json = serde_json::from_reader(BufReader::new(file)).map_err(|_| ())?;
    Ok(Class::from_json(&json))
}

const DEFAULT_WORKERS: usize = 4;

#[derive(Debug, Clone)]
enum Verdict {
    Eq,
    EqInBound,
    ProbablyEq,
    Unknown,
    Neq(Input),
}

impl Verdict {
    fn union(lhs: Self, rhs: Self) -> Self {
        match (lhs, rhs) {
            (Verdict::Neq(w), _) | (_, Verdict::Neq(w)) => Verdict::Neq(w),
            (Verdict::Unknown, _) | (_, Verdict::Unknown) => Verdict::Unknown,
            (Verdict::ProbablyEq, _) | (_, Verdict::ProbablyEq) => Verdict::ProbablyEq,
            (Verdict::EqInBound, _) | (_, Verdict::EqInBound) => Verdict::EqInBound,
            (Verdict::Eq, Verdict::Eq) => Verdict::Eq,
        }
    }
}

fn are_equiv<I: ConcolicPathsIter>(
    args: I::Args,
    class_old: Class,
    class_new: Class,
    method: &Method,
    step_bound: u32,
    deadline: Instant,
) -> Verdict {
    let mut iter_old = I::new(class_old.clone(), method, args.clone());
    let mut iter_new = I::new(class_new.clone(), method, args);
    let checker = Checker {
        old: Interpreter::new(class_old),
        new: Interpreter::new(class_new),
        method,
        step_bound,
    };

    let mut old_runs: Vec<Run> = Vec::new();
    let mut new_runs: Vec<Run> = Vec::new();
    let mut result = Verdict::Eq;

    while Instant::now() < deadline {
        let mut progressed = false;
        if let Some(old) = iter_old.next() {
            progressed = true;
            let pairs = new_runs.iter().map(|new| (&old, new));
            result = Verdict::union(result, checker.check_cases(pairs, deadline));
            old_runs.push(old);
        }
        if let Some(new) = iter_new.next() {
            progressed = true;
            let pairs = old_runs.iter().map(|old| (old, &new));
            result = Verdict::union(result, checker.check_cases(pairs, deadline));
            new_runs.push(new);
        }
        if let Verdict::Neq(_) = result {
            return result;
        }
        if !progressed {
            if iter_old.had_didnotfinish() || iter_new.had_didnotfinish() {
                result = Verdict::union(result, Verdict::EqInBound);
            }
            if iter_old.solver_unknown() || iter_new.solver_unknown() {
                result = Verdict::union(result, Verdict::ProbablyEq);
            }
            if iter_old.had_unimplemented() || iter_new.had_unimplemented() {
                result = Verdict::union(result, Verdict::Unknown);
            }
            // Every path of both versions has been compared.
            return result;
        }
    }
    // The time is up, and we haven't seen any neq cases, probably eq
    Verdict::ProbablyEq
}

/// Whether two results are concretely different.
fn results_differ(r1: &ExeResult, r2: &ExeResult) -> bool {
    r1 != r2
        && !matches!(
            (r1, r2),
            (ExeResult::Done(Some((o1, _))), ExeResult::Done(Some((o2, _)))) if o1.are_concrete_equal(o2)
        )
}

struct Checker<'a> {
    old: Interpreter,
    new: Interpreter,
    method: &'a Method,
    step_bound: u32,
}

impl Checker<'_> {
    fn check_cases<'b>(
        &self,
        mut cases: impl Iterator<Item = (&'b Run, &'b Run)>,
        deadline: Instant,
    ) -> Verdict {
        let mut result = Verdict::Eq;
        while Instant::now() < deadline
            && let Some((a, b)) = cases.next()
        {
            result = Verdict::union(result, self.check_case(a, b));
        }
        result
    }

    fn check_case(&self, (input1, p1, r1): &Run, (input2, p2, r2): &Run) -> Verdict {
        if r1 == r2 {
            return Verdict::Eq;
        }

        // for Ok results it's enough to check if the symbolic values are equal
        if let (ExeResult::Done(Some((o1, _))), ExeResult::Done(Some((o2, _)))) = (r1, r2)
            && o1.are_symbolic_equal(o2)
        {
            return Verdict::Eq;
        }

        // if for both cases we use the same concrete value we as inputs we can save some time
        // non-static methods get the reference to the object calling as an input
        let same_input = input1
            .0
            .iter()
            .zip(&input2.0)
            .all(|(a, b)| (a.is_ref() && b.is_ref() && a == b) || a.are_concrete_equal(b));
        if same_input && results_differ(r1, r2) {
            return Verdict::Neq(input1.clone());
        }

        if trivially_disjoint(p1, p2) {
            // No input follows both paths.
            return Verdict::Eq;
        }

        let s = interpreter::new_solver();
        for c in p1.iter().chain(p2) {
            s.assert(c);
        }
        match s.check() {
            // No input follows both paths.
            SatResult::Unsat => return Verdict::Eq,
            SatResult::Unknown => return Verdict::ProbablyEq,
            // Sat: try an input that follows both paths.
            SatResult::Sat => {
                let (old_res, new_res) = self.run_model(&s, input1);
                if let Ok(old_res) = old_res
                    && let Ok(new_res) = new_res
                    && matches!(
                        (&old_res, &new_res),
                        (ExeResult::Done(_), ExeResult::Done(_))
                    )
                    && results_differ(&old_res, &new_res)
                {
                    return Verdict::Neq(input_from_model(&s.get_model().unwrap(), input1));
                }
            }
        }
        if let (ExeResult::Done(Some(out1)), ExeResult::Done(Some(out2))) = (r1, r2) {
            let sym_out1 = out1.0.symbolic_values(&out1.1);
            let sym_out2 = out2.0.symbolic_values(&out2.1);
            if sym_out1.len() == sym_out2.len() {
                let sym_bools: Box<_> = sym_out1
                    .iter()
                    .zip(&sym_out2)
                    .map(|(d1, d2)| d1.eq(d2))
                    .collect();
                s.assert(Bool::and(&sym_bools).not());
            }
        }
        match s.check() {
            SatResult::Unsat => Verdict::Eq,
            SatResult::Unknown => Verdict::ProbablyEq,
            // Sat: some input follows both paths and the results differ.
            SatResult::Sat => {
                let (old_res, new_res) = match self.run_model(&s, input1) {
                    (Ok(a), Ok(b)) => (a, b),
                    (_, Err(Unimplemented)) | (Err(Unimplemented), _) => return Verdict::Unknown,
                    _ => return Verdict::EqInBound,
                };
                assert!(
                    results_differ(&old_res, &new_res),
                    "the solver found differing results, but the runs agree"
                );
                Verdict::Neq(input_from_model(&s.get_model().unwrap(), input1))
            }
        }
    }

    /// Runs both versions on the input the solver's model assigns.
    fn run_model(
        &self,
        solver: &Solver,
        input: &Input,
    ) -> (
        Result<ExeResult, InterpError>,
        Result<ExeResult, InterpError>,
    ) {
        let input = input_from_model(&solver.get_model().unwrap(), input);
        let (_, old) = self
            .old
            .interpret(self.method, input.clone(), self.step_bound);
        let (_, new) = self.new.interpret(self.method, input, self.step_bound);
        (old, new)
    }
}

/// `(not a)` -> (a, false); anything else -> (b, true).
fn literal(b: &Bool) -> (Bool, bool) {
    if b.safe_decl().is_ok_and(|d| d.kind() == DeclKind::Not) {
        (b.nth_child(0).unwrap().as_bool().unwrap(), false)
    } else {
        (b.clone(), true)
    }
}

/// Some constraint in `p1` is the syntactic negation of one in `p2`.
fn trivially_disjoint(p1: &[Bool], p2: &[Bool]) -> bool {
    let lits: HashSet<(Bool, bool)> = p1.iter().map(literal).collect();
    p2.iter()
        .map(literal)
        .any(|(atom, pol)| lits.contains(&(atom, !pol)))
}
