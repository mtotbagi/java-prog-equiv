# Fulmen: equivalence checking for Java methods

Fulmen (the `prog-equiv` binary) decides whether two versions of a Java program are equivalent.
It prints `eq`, `neq` or
`unknown`.

The repository also includes the `eqbench` crate, a harness that can run equivalence checkers on
[EqBench](https://github.com/shrBadihi/EqBench).

## Results

On the 248 EqBench pairs, with 1800 s and 2 GiB per pair:

| Tool | Correct | F1 | eq precision / recall | neq precision / recall | Mean time |
|---|---|---|---|---|---|
| Fulmen (relaxed) | 177/248 | 0.765 | 0.811 / 0.793 | 0.886 / 0.619 | 17.7 s |
| Fulmen (strict) | 121/248 | 0.634 | 0.962 / 0.378 | 0.875 / 0.619 | 19.0 s |
| JBMC | 88/248 | 0.501 | 1.000 / 0.215 | 0.855 / 0.522 | 281.6 s |
| Jazzer | 85/248 | 0.403 | - / 0.000 | 0.867 / 0.752 | 813.7 s |
| Java Ranger | 76/248 | 0.462 | 0.975 / 0.289 | 0.881 / 0.327 | 534.8 s |
| PASDA | 66/248 | 0.422 | 0.964 / 0.200 | 1.000 / 0.345 | 290.4 s |

To read more about the full data see:
[eqbench/tools/README.md](eqbench/tools/README.md).

## Setup

You need [Nix](https://nixos.org/download) with flakes. The dev shell has the
Rust toolchain, Z3, JDK 21, jvm2json, `just`, `cargo-nextest` and
`cargo-machete`.

```sh
git clone --recurse-submodules <this repo>
# if you already cloned without the submodule:
git submodule update --init

nix --extra-experimental-features 'nix-command flakes' develop
```

On Apple Silicon, jvm2json runs through Rosetta. This needs
`extra-platforms = x86_64-darwin` in `nix.conf`.

## Usage

Build the benchmark cases, then Fulmen:

```sh
just eqbench build                     # javac + jvm2json for every case, into target/eqbench/
cargo build --release -p prog-equiv
```

Check one pair. Fulmen takes the two version directories that `eqbench build`
creates, and reads the case's `J-Desc.json` to find the method to compare:

```sh
just eqbench details caldat-julday-Eq  # metadata and source diff of one case
./target/release/prog-equiv \
    target/eqbench/cases/caldat-julday-Eq/old \
    target/eqbench/cases/caldat-julday-Eq/new \
    snippet --timeout 60 --strictness strict
```

Options:

| Option | Default | Meaning |
|---|---|---|
| `--timeout` | 10 s, or `EQBENCH_TIMEOUT` if set | Time budget. Fulmen keeps 1 s back so it can print its answer before the deadline. |
| `--step-bound` | 1000 | Maximum interpreter steps per run. |
| `--strictness` | `relaxed` | `strict` or `relaxed`, see [Verdicts](#verdicts). |

Run all 248 cases and draw the plots:

```sh
just eqbench analyse --timeout 1800 --jobs 6 --memory 2048 \
    --output eqbench/results/prog-equiv-relaxed-1800.jsonl \
    ./target/release/prog-equiv --strictness relaxed
just eqbench-plot eqbench/results/*-1800.jsonl
```

To run a reference tool, give its directory instead, for example
`just eqbench analyse ./eqbench/tools/jbmc`. See
[eqbench/tools/README.md](eqbench/tools/README.md).

## Verdicts
Fulmen has two modes:
- strict, where it only outputs `eq`, if it was able to fully check the two programs within the given step-bound, and found no witness for non-equivalence.
If it found no witness, but had to skip some cases it outputs `unknown`
- relaxed, where if it found no witness for non-equivalence within the cases it will output `eq`

Note that the modes only change when outputs are `eq` or `unknown`. In all modes of operation a `neq` verdict means (absent of bugs) that the two Java programs are non-equivalent.

## Limitations
Fulmen does not support 
- multiple classes, 
- classes without a no-argument constructor,
- reference parameters in the entry method other than `this`.

Paths are explored on several threads. This introduces non-determinism, so repeated runs may give different verdicts.
