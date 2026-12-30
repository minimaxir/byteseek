# Benchmarks

## Charts

The charts, like the one in the README, were measured on an Apple M3 Pro with an earlier version. The tables below them time other searches, so the two can't be compared.

### vs. ripgrep (CLI only)

![](docs/cli_speedup-light.min.svg)
![](docs/cli_timings-light.min.svg)

### vs. Python

![](docs/python_speedup-light.min.svg)
![](docs/python_timings-light.min.svg)

## System

Most results compare the release `v0.1.1` with pull request [#2](https://github.com/minimaxir/byteseek/pull/2). The ones that need large downloads were not measured again: they are under [Earlier Results on an M5 Ultra](#earlier-results-on-an-m5-ultra), and their times and speedups can't be compared with the others.

| | |
|---|---|
| Machine | Mac, Apple M3 Pro: 12 cores (6 Performance, 6 Efficiency), 18 GB of memory |
| System | macOS 27.3 (26C62), arm64, on AC power |
| Rust | 1.100.0, `release` profile (`lto = "fat"`, one codegen unit), no `RUSTFLAGS` |
| ripgrep | 16.0.0 |
| agrep | TRE 0.9.0 |
| Python | 3.13.18; pyahocorasick 2.3.1, orjson 3.13.0, rtoml 0.14.0, PyYAML 6.0.5 |
| Versions | `v0.1.1` (`c094bb2`) and PR #2 (`df00538`), with the same benchmark code |
| Date | December 29, 2026 |

Both versions were run twice, taking turns suite by suite, in the opposite order the second time. Each time is the lower median of the two runs. "Speedup" is the time of `v0.1.1` by the time of PR #2: above 1x, PR #2 is faster. Speedups from 1.2x and slowdowns over 5% are in bold. Code that is the same in both versions differed by up to 9%, so single differences below about 10% may be noise.

## Known Slowdowns

38 of the 141 library benchmarks are more than 5% slower than `v0.1.1`:

- **Exact paths in JSON, up to 230x as long:** `v0.1.1` stopped at the value and only checked that the first and last bracket of the document belong together. It returned a match for `{"service":{"name":"auth"},"events":[{"a":1},{"a":2}`, for example. PR #2 first checks that all brackets of the document are closed, so the time grows with its size: 82 µs instead of 1.6 µs with 10,000 events. Other JSON searches are slower too.
- **Boolean line counts:** the lines of this synthetic log often have the terms looked for. Finding the lines instead of counting them is faster than before.
- **Case-insensitive text beyond ASCII**, in the [comparison with ripgrep](#vs-ripgrep): `v0.1.1` only folded ASCII letters, and warned about it. PR #2 folds all of Unicode like ripgrep, and takes 10.6 ms instead of 2.7 ms.
- **Command line:** most short searches take 0.2 to 0.4 ms longer.

| Benchmark | v0.1.1 | PR #2 | Speedup |
|---|---:|---:|---:|
| `structured_path_limits/path_limit_1` | 349 ns | 80.3 µs | **0.0043x** |
| `structured_path_limits/value_limit_1` | 423 ns | 80.1 µs | **0.0053x** |
| `structured_json_lines/find_lines/10000` | 2.24 µs | 114.1 µs | **0.020x** |
| `structured_json_find/path_value/10000` | 1.64 µs | 81.9 µs | **0.020x** |
| `structured_json_lines/find_lines/1000` | 2.24 µs | 51.4 µs | **0.044x** |
| `structured_json_find/path_value/1000` | 1.58 µs | 29.8 µs | **0.053x** |
| `generalization/json_string_heavy/predicate` | 52.7 µs | 271.5 µs | **0.19x** |
| `structured_json_find/path/10000` | 26.0 µs | 113.6 µs | **0.23x** |
| `generalization/json_string_heavy/path_value_miss` | 53.0 µs | 210.1 µs | **0.25x** |
| `generalization/json_string_heavy/value` | 86.4 µs | 336.1 µs | **0.26x** |
| `generalization/json_nested_keys/value` | 97.5 µs | 234.7 µs | **0.42x** |
| `structured_json_find/path/1000` | 26.1 µs | 54.2 µs | **0.48x** |
| `structured_json_find/value/1000` | 35.3 µs | 71.5 µs | **0.49x** |
| `structured_json_predicates/datetime/1000` | 65.8 µs | 121.1 µs | **0.54x** |
| `structured_path_limits/path_unlimited_baseline` | 132.3 µs | 242.7 µs | **0.55x** |
| `structured_json_predicates/numeric/1000` | 69.5 µs | 116.4 µs | **0.60x** |
| `generalization/json_nested_keys/predicate` | 169.7 µs | 278.8 µs | **0.61x** |
| `structured_json_predicates/cross_field/1000` | 57.9 µs | 90.7 µs | **0.64x** |
| `boolean_queries/boolean_complex_line_count/120000` | 293.1 µs | 441.6 µs | **0.66x** |
| `boolean_queries/boolean_complex_line_count/20000` | 73.2 µs | 106.5 µs | **0.69x** |
| `structured_path_limits/value_unlimited_baseline` | 174.1 µs | 235.6 µs | **0.74x** |
| `boolean_queries/boolean_and_line_count/120000` | 76.8 µs | 103.4 µs | **0.74x** |
| `structured_json_find/value/10000` | 182.3 µs | 238.6 µs | **0.76x** |
| `structured_json_predicates/cross_field/10000` | 308.9 µs | 363.0 µs | **0.85x** |
| `structured_toml_find/value/10000` | 213.4 µs | 242.3 µs | **0.88x** |
| `structured_yaml_find/path/10000` | 43.8 µs | 49.4 µs | **0.89x** |
| `boolean_queries/baseline_and_union_line_count/120000` | 90.6 µs | 101.8 µs | **0.89x** |
| `approximate_dna_like/multi_pattern/250000` | 144.0 µs | 156.7 µs | **0.92x** |
| `structured_json_predicates/numeric/10000` | 466.9 µs | 503.1 µs | **0.93x** |
| `structured_json_predicates/datetime/10000` | 490.0 µs | 524.1 µs | **0.94x** |
| `approach_comparison_single_thread_in_memory/byteseek/single_ascii_insensitive/20000` | 62.2 µs | 66.5 µs | **0.94x** |
| `approach_comparison_single_thread_in_memory/byteseek/single_ascii_insensitive/120000` | 367.5 µs | 392.5 µs | **0.94x** |
| `approach_comparison_single_thread_in_memory/byteseek/multi_ascii_insensitive/120000` | 960.2 µs | 1.02 ms | **0.94x** |
| `approach_comparison_single_thread_in_memory/byteseek/multi_ascii_insensitive/20000` | 166.1 µs | 176.9 µs | **0.94x** |
| `approach_comparison_single_thread_in_memory/byteseek/single_sensitive/120000` | 234.8 µs | 248.8 µs | **0.94x** |
| `approach_comparison_single_thread_in_memory/byteseek/multi_sensitive/20000` | 129.5 µs | 137.1 µs | **0.94x** |
| `generalization/yaml_sections/value` | 187.0 µs | 197.7 µs | **0.95x** |
| `approach_comparison_single_thread_in_memory/byteseek/multi_sensitive/120000` | 736.1 µs | 777.1 µs | **0.95x** |

## Largest Speedups

| Benchmark | v0.1.1 | PR #2 | Speedup |
|---|---:|---:|---:|
| `boolean_queries/boolean_and_find_lines/120000` | 718.8 µs | 188.3 µs | **3.82x** |
| `boolean_queries/boolean_and_find_lines/20000` | 146.7 µs | 40.1 µs | **3.66x** |
| `boolean_queries/boolean_complex_find_lines/120000` | 2.72 ms | 1.42 ms | **1.92x** |
| `boolean_queries/boolean_complex_find_lines/20000` | 528.0 µs | 299.3 µs | **1.76x** |
| `structured_yaml_find/path_value/1000` | 5.25 µs | 3.41 µs | **1.54x** |
| `structured_yaml_lines/find_lines/1000` | 5.47 µs | 3.66 µs | **1.49x** |

## Library

All 141 [Criterion](https://github.com/bheisler/criterion.rs) benchmarks of the library, in memory unless their name says otherwise. The mean is geometric. `approach_comparison` also times other libraries, which account for 2 of its slower results.

| Suite | Benchmarks | Mean speedup | At least 1.2x faster | Over 5% slower |
|---|---:|---:|---:|---:|
| `search_bench` | 28 | 1.11x | 4 | 4 |
| `approximate_bench` | 12 | 1.00x | 0 | 1 |
| `structured_bench` | 46 | 0.53x | 2 | 20 |
| `generalization_bench` | 7 | 0.43x | 0 | 6 |
| `reporting_bench` | 14 | 1.00x | 0 | 0 |
| `file_traversal_bench` | 10 | 1.03x | 0 | 0 |
| `approach_comparison` | 24 | 0.97x | 0 | 9 |

<details>
<summary><code>search_bench</code></summary>

| Benchmark | v0.1.1 | PR #2 | Speedup |
|---|---:|---:|---:|
| `boolean_queries/baseline_and_union_line_count/20000` | 27.7 µs | 28.5 µs | 0.97x |
| `boolean_queries/baseline_and_union_line_count/120000` | 90.6 µs | 101.8 µs | **0.89x** |
| `boolean_queries/baseline_complex_union_line_count/20000` | 70.3 µs | 71.2 µs | 0.99x |
| `boolean_queries/baseline_complex_union_line_count/120000` | 397.9 µs | 404.6 µs | 0.98x |
| `boolean_queries/boolean_and_find_lines/20000` | 146.7 µs | 40.1 µs | **3.66x** |
| `boolean_queries/boolean_and_find_lines/120000` | 718.8 µs | 188.3 µs | **3.82x** |
| `boolean_queries/boolean_and_line_count/20000` | 25.9 µs | 24.4 µs | 1.06x |
| `boolean_queries/boolean_and_line_count/120000` | 76.8 µs | 103.4 µs | **0.74x** |
| `boolean_queries/boolean_complex_find_lines/20000` | 528.0 µs | 299.3 µs | **1.76x** |
| `boolean_queries/boolean_complex_find_lines/120000` | 2.72 ms | 1.42 ms | **1.92x** |
| `boolean_queries/boolean_complex_line_count/20000` | 73.2 µs | 106.5 µs | **0.69x** |
| `boolean_queries/boolean_complex_line_count/120000` | 293.1 µs | 441.6 µs | **0.66x** |
| `count_without_materialization/multi_direct` | 16.4 µs | 15.3 µs | 1.07x |
| `count_without_materialization/multi_materialized_baseline` | 18.2 µs | 18.1 µs | 1.00x |
| `count_without_materialization/single_direct` | 5.97 µs | 5.92 µs | 1.01x |
| `count_without_materialization/single_materialized_baseline` | 6.64 µs | 6.61 µs | 1.00x |
| `dna_like/multi_pattern/250000` | 39.5 µs | 39.1 µs | 1.01x |
| `dna_like/multi_pattern/1000000` | 93.9 µs | 93.6 µs | 1.00x |
| `dna_like/single_pattern/250000` | 13.2 µs | 13.0 µs | 1.01x |
| `dna_like/single_pattern/1000000` | 22.6 µs | 22.5 µs | 1.01x |
| `multi_pattern/source_code_tokens` | 84.7 µs | 84.7 µs | 1.00x |
| `overlap_and_lines/line_auto_dispatch` | 480.4 µs | 475.8 µs | 1.01x |
| `overlap_and_lines/line_parallel` | 479.4 µs | 476.3 µs | 1.01x |
| `overlap_and_lines/overlap_heavy` | 189.0 µs | 190.1 µs | 0.99x |
| `single_pattern/ascii_insensitive_logs/2000` | 5.45 µs | 5.40 µs | 1.01x |
| `single_pattern/ascii_insensitive_logs/20000` | 22.0 µs | 21.6 µs | 1.02x |
| `single_pattern/sensitive_logs/2000` | 6.70 µs | 6.67 µs | 1.00x |
| `single_pattern/sensitive_logs/20000` | 24.8 µs | 24.3 µs | 1.02x |

</details>

<details>
<summary><code>approximate_bench</code></summary>

| Benchmark | v0.1.1 | PR #2 | Speedup |
|---|---:|---:|---:|
| `approximate_dna_like/multi_pattern/250000` | 144.0 µs | 156.7 µs | **0.92x** |
| `approximate_dna_like/multi_pattern/1000000` | 461.1 µs | 462.9 µs | 1.00x |
| `approximate_dna_like/single_pattern/250000` | 43.8 µs | 43.1 µs | 1.02x |
| `approximate_dna_like/single_pattern/1000000` | 101.2 µs | 95.7 µs | 1.06x |
| `approximate_multi_pattern/source_code_tokens` | 221.6 µs | 225.9 µs | 0.98x |
| `approximate_overlap_and_lines/line_find_lines` | 508.8 µs | 506.3 µs | 1.00x |
| `approximate_overlap_and_lines/line_parallel_api_sequential_fallback` | 508.6 µs | 505.8 µs | 1.01x |
| `approximate_overlap_and_lines/overlap_heavy` | 410.4 µs | 401.6 µs | 1.02x |
| `approximate_single_pattern/ascii_insensitive_logs/2000` | 19.0 µs | 19.0 µs | 1.00x |
| `approximate_single_pattern/ascii_insensitive_logs/20000` | 51.4 µs | 51.3 µs | 1.00x |
| `approximate_single_pattern/sensitive_logs/2000` | 25.9 µs | 25.8 µs | 1.00x |
| `approximate_single_pattern/sensitive_logs/20000` | 64.5 µs | 64.5 µs | 1.00x |

</details>

<details>
<summary><code>structured_bench</code></summary>

| Benchmark | v0.1.1 | PR #2 | Speedup |
|---|---:|---:|---:|
| `structured_json_find/path/1000` | 26.1 µs | 54.2 µs | **0.48x** |
| `structured_json_find/path/10000` | 26.0 µs | 113.6 µs | **0.23x** |
| `structured_json_find/path_value/1000` | 1.58 µs | 29.8 µs | **0.053x** |
| `structured_json_find/path_value/10000` | 1.64 µs | 81.9 µs | **0.020x** |
| `structured_json_find/value/1000` | 35.3 µs | 71.5 µs | **0.49x** |
| `structured_json_find/value/10000` | 182.3 µs | 238.6 µs | **0.76x** |
| `structured_json_lines/find_lines/1000` | 2.24 µs | 51.4 µs | **0.044x** |
| `structured_json_lines/find_lines/10000` | 2.24 µs | 114.1 µs | **0.020x** |
| `structured_json_predicates/cross_field/1000` | 57.9 µs | 90.7 µs | **0.64x** |
| `structured_json_predicates/cross_field/10000` | 308.9 µs | 363.0 µs | **0.85x** |
| `structured_json_predicates/datetime/1000` | 65.8 µs | 121.1 µs | **0.54x** |
| `structured_json_predicates/datetime/10000` | 490.0 µs | 524.1 µs | **0.94x** |
| `structured_json_predicates/numeric/1000` | 69.5 µs | 116.4 µs | **0.60x** |
| `structured_json_predicates/numeric/10000` | 466.9 µs | 503.1 µs | **0.93x** |
| `structured_path_limits/path_limit_1` | 349 ns | 80.3 µs | **0.0043x** |
| `structured_path_limits/path_unlimited_baseline` | 132.3 µs | 242.7 µs | **0.55x** |
| `structured_path_limits/value_limit_1` | 423 ns | 80.1 µs | **0.0053x** |
| `structured_path_limits/value_unlimited_baseline` | 174.1 µs | 235.6 µs | **0.74x** |
| `structured_toml_find/path/1000` | 8.30 µs | 8.38 µs | 0.99x |
| `structured_toml_find/path/10000` | 8.33 µs | 8.31 µs | 1.00x |
| `structured_toml_find/path_value/1000` | 505 ns | 506 ns | 1.00x |
| `structured_toml_find/path_value/10000` | 504 ns | 504 ns | 1.00x |
| `structured_toml_find/value/1000` | 42.5 µs | 42.1 µs | 1.01x |
| `structured_toml_find/value/10000` | 213.4 µs | 242.3 µs | **0.88x** |
| `structured_toml_lines/find_lines/1000` | 722 ns | 721 ns | 1.00x |
| `structured_toml_lines/find_lines/10000` | 717 ns | 718 ns | 1.00x |
| `structured_toml_predicates/cross_field/1000` | 78.5 µs | 73.1 µs | 1.07x |
| `structured_toml_predicates/cross_field/10000` | 521.3 µs | 500.1 µs | 1.04x |
| `structured_toml_predicates/datetime/1000` | 96.4 µs | 90.0 µs | 1.07x |
| `structured_toml_predicates/datetime/10000` | 670.4 µs | 648.7 µs | 1.03x |
| `structured_toml_predicates/numeric/1000` | 96.6 µs | 88.2 µs | 1.10x |
| `structured_toml_predicates/numeric/10000` | 664.2 µs | 622.5 µs | 1.07x |
| `structured_yaml_find/path/1000` | 17.8 µs | 16.1 µs | 1.11x |
| `structured_yaml_find/path/10000` | 43.8 µs | 49.4 µs | **0.89x** |
| `structured_yaml_find/path_value/1000` | 5.25 µs | 3.41 µs | **1.54x** |
| `structured_yaml_find/path_value/10000` | 30.8 µs | 32.0 µs | 0.96x |
| `structured_yaml_find/value/1000` | 52.5 µs | 51.3 µs | 1.02x |
| `structured_yaml_find/value/10000` | 330.7 µs | 311.4 µs | 1.06x |
| `structured_yaml_lines/find_lines/1000` | 5.47 µs | 3.66 µs | **1.49x** |
| `structured_yaml_lines/find_lines/10000` | 31.4 µs | 31.7 µs | 0.99x |
| `structured_yaml_predicates/cross_field/1000` | 38.9 µs | 39.3 µs | 0.99x |
| `structured_yaml_predicates/cross_field/10000` | 193.6 µs | 165.6 µs | 1.17x |
| `structured_yaml_predicates/datetime/1000` | 88.5 µs | 85.4 µs | 1.04x |
| `structured_yaml_predicates/datetime/10000` | 669.0 µs | 620.8 µs | 1.08x |
| `structured_yaml_predicates/numeric/1000` | 92.9 µs | 84.2 µs | 1.10x |
| `structured_yaml_predicates/numeric/10000` | 656.7 µs | 612.4 µs | 1.07x |

</details>

<details>
<summary><code>generalization_bench</code></summary>

| Benchmark | v0.1.1 | PR #2 | Speedup |
|---|---:|---:|---:|
| `generalization/json_nested_keys/predicate` | 169.7 µs | 278.8 µs | **0.61x** |
| `generalization/json_nested_keys/value` | 97.5 µs | 234.7 µs | **0.42x** |
| `generalization/json_string_heavy/path_value_miss` | 53.0 µs | 210.1 µs | **0.25x** |
| `generalization/json_string_heavy/predicate` | 52.7 µs | 271.5 µs | **0.19x** |
| `generalization/json_string_heavy/value` | 86.4 µs | 336.1 µs | **0.26x** |
| `generalization/yaml_sections/predicate` | 181.1 µs | 188.2 µs | 0.96x |
| `generalization/yaml_sections/value` | 187.0 µs | 197.7 µs | **0.95x** |

</details>

<details>
<summary><code>reporting_bench</code></summary>

| Benchmark | v0.1.1 | PR #2 | Speedup |
|---|---:|---:|---:|
| `reporting_exact_generation/search_only/288` | 2.21 ms | 2.22 ms | 1.00x |
| `reporting_exact_generation/search_plus_report/288` | 2.33 ms | 2.34 ms | 0.99x |
| `reporting_renderers/exact_directory_density` | 45 ns | 45 ns | 1.01x |
| `reporting_renderers/exact_pattern_table` | 108 ns | 107 ns | 1.01x |
| `reporting_renderers/exact_summary` | 38 ns | 39 ns | 0.97x |
| `reporting_renderers/exact_top_files_table` | 400 ns | 404 ns | 0.99x |
| `reporting_renderers/structured_directory_density` | 42 ns | 42 ns | 1.01x |
| `reporting_renderers/structured_path_table` | 82 ns | 82 ns | 1.00x |
| `reporting_renderers/structured_pattern_table` | 147 ns | 144 ns | 1.03x |
| `reporting_renderers/structured_summary` | 36 ns | 37 ns | 0.96x |
| `reporting_renderers/structured_top_files_table` | 369 ns | 374 ns | 0.99x |
| `reporting_renderers/structured_value_table` | 80 ns | 80 ns | 0.99x |
| `reporting_structured_generation/search_only/192` | 1.71 ms | 1.65 ms | 1.03x |
| `reporting_structured_generation/search_plus_report/192` | 1.84 ms | 1.77 ms | 1.04x |

</details>

<details>
<summary><code>file_traversal_bench</code></summary>

| Benchmark | v0.1.1 | PR #2 | Speedup |
|---|---:|---:|---:|
| `file_traversal_approximate/ignore_gitignore/49` | 1.42 ms | 1.41 ms | 1.00x |
| `file_traversal_approximate/respect_gitignore/24` | 640.9 µs | 645.4 µs | 0.99x |
| `file_traversal_exact/ignore_gitignore/49` | 1.41 ms | 1.40 ms | 1.01x |
| `file_traversal_exact/respect_gitignore/24` | 639.6 µs | 640.8 µs | 1.00x |
| `file_traversal_structured_json/ignore_gitignore/49` | 1.44 ms | 1.32 ms | 1.09x |
| `file_traversal_structured_json/respect_gitignore/24` | 645.2 µs | 643.8 µs | 1.00x |
| `file_traversal_structured_toml/ignore_gitignore/49` | 1.41 ms | 1.33 ms | 1.06x |
| `file_traversal_structured_toml/respect_gitignore/24` | 642.0 µs | 652.1 µs | 0.98x |
| `file_traversal_structured_yaml/ignore_gitignore/49` | 1.46 ms | 1.32 ms | 1.11x |
| `file_traversal_structured_yaml/respect_gitignore/24` | 668.3 µs | 642.5 µs | 1.04x |

</details>

<details>
<summary><code>approach_comparison</code></summary>

| Benchmark | v0.1.1 | PR #2 | Speedup |
|---|---:|---:|---:|
| `approach_comparison_single_thread_in_memory/byteseek/multi_ascii_insensitive/20000` | 166.1 µs | 176.9 µs | **0.94x** |
| `approach_comparison_single_thread_in_memory/byteseek/multi_ascii_insensitive/120000` | 960.2 µs | 1.02 ms | **0.94x** |
| `approach_comparison_single_thread_in_memory/byteseek/multi_sensitive/20000` | 129.5 µs | 137.1 µs | **0.94x** |
| `approach_comparison_single_thread_in_memory/byteseek/multi_sensitive/120000` | 736.1 µs | 777.1 µs | **0.95x** |
| `approach_comparison_single_thread_in_memory/byteseek/single_ascii_insensitive/20000` | 62.2 µs | 66.5 µs | **0.94x** |
| `approach_comparison_single_thread_in_memory/byteseek/single_ascii_insensitive/120000` | 367.5 µs | 392.5 µs | **0.94x** |
| `approach_comparison_single_thread_in_memory/byteseek/single_sensitive/20000` | 40.1 µs | 42.2 µs | 0.95x |
| `approach_comparison_single_thread_in_memory/byteseek/single_sensitive/120000` | 234.8 µs | 248.8 µs | **0.94x** |
| `approach_comparison_single_thread_in_memory/grep_regex/multi_ascii_insensitive/20000` | 1.63 ms | 1.67 ms | 0.98x |
| `approach_comparison_single_thread_in_memory/grep_regex/multi_ascii_insensitive/120000` | 9.89 ms | 10.2 ms | 0.97x |
| `approach_comparison_single_thread_in_memory/grep_regex/multi_sensitive/20000` | 529.7 µs | 530.3 µs | 1.00x |
| `approach_comparison_single_thread_in_memory/grep_regex/multi_sensitive/120000` | 3.18 ms | 3.15 ms | 1.01x |
| `approach_comparison_single_thread_in_memory/grep_regex/single_ascii_insensitive/20000` | 659.5 µs | 720.4 µs | **0.92x** |
| `approach_comparison_single_thread_in_memory/grep_regex/single_ascii_insensitive/120000` | 4.01 ms | 4.39 ms | **0.91x** |
| `approach_comparison_single_thread_in_memory/grep_regex/single_sensitive/20000` | 342.5 µs | 351.4 µs | 0.97x |
| `approach_comparison_single_thread_in_memory/grep_regex/single_sensitive/120000` | 2.08 ms | 2.14 ms | 0.97x |
| `approach_comparison_single_thread_in_memory/std_pipeline/multi_ascii_insensitive/20000` | 2.90 ms | 2.91 ms | 1.00x |
| `approach_comparison_single_thread_in_memory/std_pipeline/multi_ascii_insensitive/120000` | 17.6 ms | 17.5 ms | 1.00x |
| `approach_comparison_single_thread_in_memory/std_pipeline/multi_sensitive/20000` | 600.3 µs | 615.2 µs | 0.98x |
| `approach_comparison_single_thread_in_memory/std_pipeline/multi_sensitive/120000` | 3.60 ms | 3.69 ms | 0.98x |
| `approach_comparison_single_thread_in_memory/std_pipeline/single_ascii_insensitive/20000` | 1.14 ms | 1.17 ms | 0.98x |
| `approach_comparison_single_thread_in_memory/std_pipeline/single_ascii_insensitive/120000` | 6.91 ms | 7.10 ms | 0.97x |
| `approach_comparison_single_thread_in_memory/std_pipeline/single_sensitive/20000` | 325.9 µs | 324.4 µs | 1.00x |
| `approach_comparison_single_thread_in_memory/std_pipeline/single_sensitive/120000` | 1.99 ms | 1.99 ms | 1.00x |

</details>

## vs. ripgrep

The same search by both tools, on synthetic logs. "vs. ripgrep" is ripgrep's time by byteseek's in the same runs: above 1x, byteseek is faster. The ripgrep column was measured along with PR #2.

| Group | Searches | Mean vs. ripgrep, v0.1.1 | PR #2 | Range, PR #2 | Slower than ripgrep |
|---|---:|---:|---:|---:|---:|
| Synthetic logs, libraries in memory, one thread | 20 | 3.86x | 3.72x | 1.56x to 14.8x | 0 |
| Synthetic logs, command line, counts, one thread | 15 | 2.09x | 1.75x | 1.09x to 3.50x | 0 |
| Synthetic logs, command line, numbered lines, one thread | 15 | 1.83x | 1.59x | 1.10x to 3.38x | 0 |

<details>
<summary>Synthetic logs, libraries in memory, one thread</summary>

| Search | v0.1.1 | PR #2 | ripgrep | vs. ripgrep, v0.1.1 | PR #2 |
|---|---:|---:|---:|---:|---:|
| `eight_sensitive/20000` | 345.8 µs | 355.8 µs | 553.9 µs | 1.59x | 1.56x |
| `eight_sensitive/120000` | 1.38 ms | 1.45 ms | 3.30 ms | 2.37x | 2.28x |
| `multi_ascii_insensitive/20000` | 166.1 µs | 176.8 µs | 1.12 ms | 6.83x | 6.35x |
| `multi_ascii_insensitive/120000` | 960.4 µs | 1.02 ms | 6.78 ms | 7.10x | 6.62x |
| `multi_sensitive/20000` | 129.4 µs | 137.1 µs | 383.2 µs | 2.90x | 2.80x |
| `multi_sensitive/120000` | 735.3 µs | 777.9 µs | 2.24 ms | 2.98x | 2.88x |
| `single_ascii_insensitive/20000` | 62.3 µs | 66.8 µs | 278.7 µs | 4.52x | 4.17x |
| `single_ascii_insensitive/120000` | 367.8 µs | 395.2 µs | 1.76 ms | 4.64x | 4.45x |
| `single_sensitive/20000` | 39.9 µs | 42.2 µs | 89.6 µs | 2.24x | 2.13x |
| `single_sensitive/120000` | 234.5 µs | 247.7 µs | 540.8 µs | 2.30x | 2.18x |
| `six_sensitive/20000` | 178.7 µs | 188.0 µs | 469.9 µs | 2.59x | 2.50x |
| `six_sensitive/120000` | 1.05 ms | 1.10 ms | 2.81 ms | 2.64x | 2.55x |
| `six_shared_prefix_sensitive/20000` | 191.6 µs | 197.2 µs | 407.4 µs | 2.03x | 2.07x |
| `six_shared_prefix_sensitive/120000` | 1.10 ms | 1.11 ms | 2.41 ms | 2.12x | 2.18x |
| `sparse_multi_ascii_insensitive/20000` | 78.9 µs | 81.6 µs | 1.21 ms | 15.3x | 14.8x |
| `sparse_multi_ascii_insensitive/120000` | 478.2 µs | 496.8 µs | 7.10 ms | 14.9x | 14.3x |
| `sparse_single_sensitive/20000` | 43.5 µs | 44.3 µs | 89.4 µs | 2.06x | 2.02x |
| `sparse_single_sensitive/120000` | 253.6 µs | 258.6 µs | 546.7 µs | 2.15x | 2.11x |
| `sparse_six_ascii_insensitive/20000` | 122.1 µs | 125.7 µs | 1.25 ms | 10.3x | 9.91x |
| `sparse_six_ascii_insensitive/120000` | 733.3 µs | 757.4 µs | 7.33 ms | 10.1x | 9.68x |

</details>

<details>
<summary>Synthetic logs, command line, counts, one thread</summary>

| Search | v0.1.1 | PR #2 | ripgrep | vs. ripgrep, v0.1.1 | PR #2 |
|---|---:|---:|---:|---:|---:|
| `eight_sensitive/120000` | 3.75 ms | 4.15 ms | 6.65 ms | 1.76x | 1.60x |
| `multi_ascii_insensitive/120000` | 3.37 ms | 3.70 ms | 10.4 ms | 3.06x | 2.80x |
| `multi_sensitive/120000` | 3.03 ms | 3.31 ms | 5.49 ms | 1.79x | 1.66x |
| `single_ascii_insensitive/120000` | 2.65 ms | 2.90 ms | 4.94 ms | 1.85x | 1.70x |
| `single_sensitive/120000` | 2.53 ms | 2.78 ms | 3.70 ms | 1.47x | 1.33x |
| `six_sensitive/120000` | 3.40 ms | 3.74 ms | 5.93 ms | 1.75x | 1.59x |
| `six_shared_prefix_sensitive/120000` | 3.40 ms | 3.63 ms | 5.63 ms | 1.65x | 1.55x |
| `sparse_multi_ascii_insensitive/120000` | 2.70 ms | 3.06 ms | 10.7 ms | 3.95x | 3.49x |
| `sparse_single_sensitive/120000` | 2.43 ms | 2.77 ms | 3.73 ms | 1.52x | 1.34x |
| `sparse_six_ascii_insensitive/120000` | 2.94 ms | 3.17 ms | 11.1 ms | 3.77x | 3.50x |
| `utf8_multi/utf8` | 2.60 ms | 2.88 ms | 4.92 ms | 1.87x | 1.71x |
| `utf8_multi_ascii_insensitive/utf8` | 2.73 ms | 10.6 ms | 11.6 ms | 4.24x | 1.09x |
| `utf8_multi_whole_word/utf8` | 2.66 ms | 2.89 ms | 6.08 ms | 2.30x | 2.11x |
| `utf8_single/utf8` | 2.35 ms | 2.60 ms | 3.35 ms | 1.41x | 1.29x |
| `utf8_single_ascii/utf8` | 2.41 ms | 2.62 ms | 3.37 ms | 1.42x | 1.29x |

</details>

<details>
<summary>Synthetic logs, command line, numbered lines, one thread</summary>

| Search | v0.1.1 | PR #2 | ripgrep | vs. ripgrep, v0.1.1 | PR #2 |
|---|---:|---:|---:|---:|---:|
| `eight_sensitive/120000` | 8.40 ms | 8.71 ms | 12.1 ms | 1.44x | 1.39x |
| `multi_ascii_insensitive/120000` | 7.80 ms | 8.23 ms | 17.7 ms | 2.26x | 2.15x |
| `multi_sensitive/120000` | 5.60 ms | 5.91 ms | 8.59 ms | 1.53x | 1.45x |
| `single_ascii_insensitive/120000` | 4.59 ms | 4.87 ms | 7.78 ms | 1.70x | 1.60x |
| `single_sensitive/120000` | 3.66 ms | 3.93 ms | 5.14 ms | 1.40x | 1.31x |
| `six_sensitive/120000` | 7.00 ms | 7.25 ms | 10.3 ms | 1.48x | 1.42x |
| `six_shared_prefix_sensitive/120000` | 5.00 ms | 5.31 ms | 7.35 ms | 1.46x | 1.38x |
| `sparse_multi_ascii_insensitive/120000` | 3.01 ms | 3.19 ms | 10.8 ms | 3.62x | 3.38x |
| `sparse_single_sensitive/120000` | 2.72 ms | 2.94 ms | 3.80 ms | 1.44x | 1.29x |
| `sparse_six_ascii_insensitive/120000` | 3.69 ms | 3.98 ms | 11.3 ms | 3.07x | 2.83x |
| `utf8_multi/utf8` | 3.06 ms | 3.33 ms | 5.15 ms | 1.68x | 1.55x |
| `utf8_multi_ascii_insensitive/utf8` | 3.43 ms | 11.2 ms | 12.3 ms | 3.56x | 1.10x |
| `utf8_multi_whole_word/utf8` | 3.14 ms | 3.40 ms | 6.28 ms | 2.02x | 1.84x |
| `utf8_single/utf8` | 2.65 ms | 2.91 ms | 3.61 ms | 1.35x | 1.24x |
| `utf8_single_ascii/utf8` | 2.76 ms | 3.04 ms | 3.65 ms | 1.32x | 1.20x |

</details>

### Peak Memory

Median over the searches of each group.

| Measured | Searches | v0.1.1 | PR #2 | ripgrep |
|---|---:|---:|---:|---:|
| Peak heap in memory, searcher included, searched text excluded | 20 | 4 KiB | 5 KiB | 90 KiB |
| Peak resident set size of the command-line tools, rg reading without a memory map | 10 | 3,640 KiB | 4,224 KiB | 5,216 KiB |

## vs. agrep

Typo-tolerant searches on the command line with one thread, counting lines.

| Search | v0.1.1 | PR #2 | agrep | vs. agrep, v0.1.1 | PR #2 |
|---|---:|---:|---:|---:|---:|
| `ascii_insensitive_logs/2000` | 1.79 ms | 2.01 ms | 15.2 ms | 8.45x | 7.56x |
| `ascii_insensitive_logs/20000` | 1.98 ms | 2.21 ms | 140.1 ms | 71.1x | 63.5x |
| `ascii_insensitive_logs/80000` | 2.72 ms | 3.05 ms | 557.4 ms | 203.5x | 183.0x |
| `long_pattern/20000` | 1.88 ms | 2.15 ms | 78.0 ms | 41.4x | 36.3x |
| `long_pattern/80000` | 2.35 ms | 2.64 ms | 309.1 ms | 132.6x | 116.9x |
| `sensitive_logs/2000` | 1.78 ms | 1.99 ms | 7.04 ms | 3.97x | 3.54x |
| `sensitive_logs/20000` | 1.96 ms | 2.08 ms | 58.6 ms | 29.9x | 28.2x |
| `sensitive_logs/80000` | 2.63 ms | 2.87 ms | 231.0 ms | 87.6x | 80.6x |
| `source_code/500` | 1.79 ms | 2.02 ms | 15.7 ms | 8.71x | 7.77x |
| `source_code/2000` | 1.88 ms | 2.14 ms | 58.3 ms | 30.9x | 27.3x |

## vs. Python

`python/benchmarks/compare_benchmarks.py` with one thread: the Python bindings against the usual Python packages for the same task, on synthetic data. "vs. Python" is for PR #2.

| Task | Python | v0.1.1 | PR #2 | Python time | vs. Python |
|---|---|---:|---:|---:|---:|
| `single_pattern/sensitive_logs/2000` | re | 33.7 µs | 34.7 µs | 58.9 µs | 1.70x |
| `single_pattern/ascii_insensitive_logs/2000` | re | 32.4 µs | 33.2 µs | 205.8 µs | 6.20x |
| `single_pattern/sensitive_logs/20000` | re | 426.4 µs | 429.8 µs | 670.5 µs | 1.56x |
| `single_pattern/ascii_insensitive_logs/20000` | re | 408.0 µs | 414.5 µs | 2.13 ms | 5.14x |
| `multi_pattern/source_code_tokens` | re | 2.27 ms | 2.28 ms | 33.6 ms | 14.8x |
| `multi_pattern/source_code_tokens` | pyahocorasick | 2.27 ms | 2.28 ms | 5.87 ms | 2.58x |
| `dna_like/single_pattern/250000` | re | 15.2 µs | 16.5 µs | 450.9 µs | 27.4x |
| `dna_like/multi_pattern/250000` | re | 454.9 µs | 448.0 µs | 9.72 ms | 21.7x |
| `dna_like/multi_pattern/250000` | pyahocorasick | 454.9 µs | 448.0 µs | 2.86 ms | 6.38x |
| `dna_like/single_pattern/1000000` | re | 60.0 µs | 64.4 µs | 2.30 ms | 35.6x |
| `dna_like/multi_pattern/1000000` | re | 1.93 ms | 1.94 ms | 38.9 ms | 20.0x |
| `dna_like/multi_pattern/1000000` | pyahocorasick | 1.93 ms | 1.94 ms | 11.7 ms | 6.03x |
| `overlap_and_lines/overlap_heavy` | re | 24.3 ms | 24.4 ms | 37.4 ms | 1.53x |
| `overlap_and_lines/overlap_heavy` | pyahocorasick | 24.3 ms | 24.4 ms | 23.5 ms | 0.96x |
| `overlap_and_lines/line_auto_dispatch` | re | 36.7 ms | 37.0 ms | 249.1 ms | 6.72x |
| `overlap_and_lines/line_auto_dispatch` | pyahocorasick | 36.7 ms | 37.0 ms | 91.5 ms | 2.47x |
| `overlap_and_lines/line_parallel_workflow/1_workers` | re, thread pool | 37.9 ms | 37.6 ms | 249.3 ms | 6.62x |
| `overlap_and_lines/line_parallel_workflow/1_workers` | pyahocorasick, thread pool | 37.9 ms | 37.6 ms | 96.5 ms | 2.57x |
| `json/path_lookup/20000_events` | json | 545.5 µs | 1.22 ms | 13.3 ms | 10.8x |
| `json/path_lookup/20000_events` | orjson | 545.5 µs | 1.22 ms | 7.78 ms | 6.36x |
| `json/predicate/20000_events` | json | 3.42 ms | 4.29 ms | 14.1 ms | 3.29x |
| `json/predicate/20000_events` | orjson | 3.42 ms | 4.29 ms | 8.69 ms | 2.02x |
| `json/text_search/20000_events` | json | 977.5 µs | 1.65 ms | 34.9 ms | 21.2x |
| `json/text_search/20000_events` | orjson | 977.5 µs | 1.65 ms | 29.5 ms | 17.9x |
| `json/text_search_every_event/20000_events` | json | 8.16 ms | 9.29 ms | 51.7 ms | 5.56x |
| `json/text_search_every_event/20000_events` | orjson | 8.16 ms | 9.29 ms | 46.6 ms | 5.02x |
| `jsonl/predicate/100000_records` | json | 9.43 ms | 10.4 ms | 80.2 ms | 7.72x |
| `jsonl/predicate/100000_records` | orjson | 9.43 ms | 10.4 ms | 30.0 ms | 2.89x |
| `yaml/predicate/2000_documents` | pyyaml SafeLoader | 11.8 ms | 2.86 ms | 608.4 ms | 212.6x |
| `yaml/predicate/2000_documents` | pyyaml CSafeLoader | 11.8 ms | 2.86 ms | 76.3 ms | 26.7x |
| `yaml/text_search/2000_documents` | pyyaml SafeLoader | 11.7 ms | 2.92 ms | 624.3 ms | 213.7x |
| `yaml/text_search/2000_documents` | pyyaml CSafeLoader | 11.7 ms | 2.92 ms | 82.3 ms | 28.2x |
| `toml/path_lookup/3000_packages` | tomllib | 25.9 µs | 26.0 µs | 43.6 ms | 1678.0x |
| `toml/path_lookup/3000_packages` | rtoml | 25.9 µs | 26.0 µs | 4.02 ms | 155.0x |
| `toml/text_search/3000_packages` | tomllib | 950.5 µs | 1.12 ms | 46.2 ms | 41.2x |
| `toml/text_search/3000_packages` | rtoml | 950.5 µs | 1.12 ms | 6.56 ms | 5.85x |
| `directory/text_search/200_files` | os.walk + re | 4.64 ms | 4.73 ms | 8.48 ms | 1.79x |
| `directory/json_predicate/200_files` | os.walk + json | 11.2 ms | 13.4 ms | 32.0 ms | 2.39x |
| `directory/json_predicate/200_files` | os.walk + orjson | 11.2 ms | 13.4 ms | 19.7 ms | 1.47x |

## Earlier Results on an M5 Ultra

These need large downloads and were measured on December 28, 2026, on a Mac with an Apple M5 Ultra: 30 cores (10 Super, 20 Performance) and 96 GB of memory, with Rust 1.100.1, ripgrep 16.0.0 (rev 669cb4c755) and Python 3.13.17. **Before** is commit `a35eb76` of PR #2, not a release, and **after** is a later commit of it: `f1d1fee` for the large real files, `e8ab98c` for the comparisons with ripgrep, and `a86256a` for reading JSON, YAML, and TOML.

### Large Real Files

Command-line searches from start to end, with files in the disk cache and output read through a pipe. Each time is the fastest of 11 alternating runs. ripgrep is shown where it can do the same search.

| Data | Search | Before | After | Speedup | ripgrep |
|---|---|---:|---:|---:|---:|
| GitHub events, JSON Lines, 101 MB | `$.type` | 29.3 ms | 12.3 ms | **2.37x** | - |
| GitHub events, JSON Lines, 101 MB | `$.type == "ForkEvent"` | 25.8 ms | 11.4 ms | **2.26x** | - |
| GitHub events, JSON Lines, 101 MB | `$..login` | 141.5 ms | 26.3 ms | **5.38x** | - |
| GitHub events, JSON Lines, 101 MB | `--parse json bot` | 35.8 ms | 18.1 ms | **1.97x** | - |
| City map, one JSON document, 190 MB | `$.type` | 38.2 ms | 38.9 ms | 0.98x | - |
| OpenAPI description, YAML, 11 MB | `$..operationId` | 154.3 ms | 36.4 ms | **4.24x** | - |
| OpenAPI description, YAML, 11 MB | `--parse yaml repository` | 124.8 ms | 35.7 ms | **3.50x** | - |
| Android log, 192 MB | `-c ERROR` | 11.1 ms | 10.8 ms | 1.02x | 27.3 ms |
| Android log, 192 MB | `-j1 -o '^\S+ \S+'` | 224.2 ms | 120.8 ms | **1.86x** | 211.7 ms |
| Android log, 192 MB | `-k2 NullPointerException` | 1,178.1 ms | 12.2 ms | **96.4x** | - |
| SSH log, 73 MB | `-k1 -c password` | 9.2 ms | 8.6 ms | 1.07x | - |
| SSH log, 73 MB | `-k3 -n 'user root'` | 264.8 ms | 39.8 ms | **6.65x** | - |
| HDFS log, 1,578 MB | `-i exception` | 68.2 ms | 53.9 ms | **1.27x** | 294.2 ms |
| BGL log, 743 MB | `-n FATAL` | 87.5 ms | 73.2 ms | 1.20x | 161.7 ms |
| BGL log, 743 MB | `--json FATAL` | 817.1 ms | 177.4 ms | **4.61x** | 741.0 ms |
| CPython source | `-n import` | 65.7 ms | 62.9 ms | 1.04x | 64.9 ms |
| Linux source | `-n mutex_lock` | 966.7 ms | 937.6 ms | 1.03x | 953.1 ms |
| Linux source | `-n mutex_lock` with `--index` | 966.6 ms | 233.3 ms | **4.14x** | 951.9 ms |

The row with `--index` compares a search that uses an index with one before that couldn't. The first search with `--index` builds the index and takes two to three times as long as one without.

### ripgrep's Benchsuite

"vs. ripgrep" is ripgrep's time by byteseek's in the same run. The runs before and after were not alternated, and ripgrep itself differed by up to 20% between them, so compare the ratios rather than the times.

| Group | Searches | Mean vs. ripgrep before | After | Range after | Slower than ripgrep |
|---|---:|---:|---:|---:|---:|
| ripgrep's benchsuite, libraries in memory, one thread | 12 | 1.97x | 1.97x | 1.05x to 11.2x | 0 |
| ripgrep's benchsuite, command line, counts, one thread | 12 | 1.54x | 1.48x | 0.90x to 5.57x | 1 |
| ripgrep's benchsuite, command line, its own method | 12 | 1.34x | 1.35x | 0.98x to 5.32x | 1 |

<details>
<summary>ripgrep's benchsuite, libraries in memory, one thread</summary>

| Search | byteseek before | After | ripgrep | vs. ripgrep before | After |
|---|---:|---:|---:|---:|---:|
| `alternates/linux` | 58.1 ms | 58.3 ms | 110.1 ms | 1.91x | 1.89x |
| `alternates/subtitles_en` | 78.5 ms | 80.4 ms | 133.0 ms | 1.69x | 1.65x |
| `alternates/subtitles_ru` | 83.8 ms | 85.3 ms | 242.8 ms | 2.90x | 2.85x |
| `alternates_casei/linux` | 74.0 ms | 76.2 ms | 195.0 ms | 2.64x | 2.56x |
| `alternates_casei/subtitles_en` | 92.8 ms | 96.3 ms | 1,075.0 ms | 13.1x | 11.2x |
| `literal/linux` | 34.8 ms | 32.4 ms | 35.0 ms | 1.06x | 1.08x |
| `literal/subtitles_en` | 38.7 ms | 38.1 ms | 44.5 ms | 1.12x | 1.17x |
| `literal/subtitles_ru` | 39.5 ms | 38.5 ms | 45.7 ms | 1.17x | 1.19x |
| `literal_casei/linux` | 41.6 ms | 34.9 ms | 105.4 ms | 2.55x | 3.01x |
| `literal_casei/subtitles_en` | 49.6 ms | 50.4 ms | 132.2 ms | 2.66x | 2.62x |
| `literal_word/linux` | 34.2 ms | 33.3 ms | 35.1 ms | 1.01x | 1.05x |
| `literal_word/subtitles_en` | 37.7 ms | 40.0 ms | 44.1 ms | 1.09x | 1.10x |

</details>

<details>
<summary>ripgrep's benchsuite, command line, counts, one thread</summary>

| Search | byteseek before | After | ripgrep | vs. ripgrep before | After |
|---|---:|---:|---:|---:|---:|
| `alternates/linux` | 164.5 ms | 160.7 ms | 222.9 ms | 1.38x | 1.39x |
| `alternates/subtitles_en` | 173.7 ms | 209.6 ms | 283.5 ms | 1.46x | 1.35x |
| `alternates/subtitles_ru` | 209.0 ms | 188.7 ms | 380.9 ms | 1.90x | 2.02x |
| `alternates_casei/linux` | 205.7 ms | 196.7 ms | 303.4 ms | 1.51x | 1.54x |
| `alternates_casei/subtitles_en` | 197.4 ms | 236.9 ms | 1,320.1 ms | 6.16x | 5.57x |
| `literal/linux` | 127.3 ms | 128.3 ms | 138.3 ms | 1.11x | 1.08x |
| `literal/subtitles_en` | 119.0 ms | 147.6 ms | 180.2 ms | 1.25x | 1.22x |
| `literal/subtitles_ru` | 161.9 ms | 163.5 ms | 147.1 ms | 1.11x | 0.90x |
| `literal_casei/linux` | 166.7 ms | 162.9 ms | 220.9 ms | 1.33x | 1.36x |
| `literal_casei/subtitles_en` | 136.0 ms | 168.6 ms | 282.8 ms | 1.84x | 1.68x |
| `literal_word/linux` | 130.6 ms | 125.9 ms | 128.9 ms | 1.09x | 1.02x |
| `literal_word/subtitles_en` | 115.7 ms | 147.9 ms | 177.2 ms | 1.26x | 1.20x |

</details>

<details>
<summary>ripgrep's benchsuite, command line, its own method</summary>

| Search | byteseek before | After | ripgrep | vs. ripgrep before | After |
|---|---:|---:|---:|---:|---:|
| `alternates/linux` | 862.0 ms | 849.3 ms | 862.7 ms | 1.00x | 1.02x |
| `alternates/subtitles_en` | 220.4 ms | 238.4 ms | 311.8 ms | 1.31x | 1.31x |
| `alternates/subtitles_ru` | 249.3 ms | 239.4 ms | 422.4 ms | 1.70x | 1.76x |
| `alternates_casei/linux` | 879.1 ms | 841.1 ms | 856.9 ms | 1.05x | 1.02x |
| `alternates_casei/subtitles_en` | 243.7 ms | 253.1 ms | 1,346.3 ms | 5.39x | 5.32x |
| `literal/linux` | 858.6 ms | 834.1 ms | 847.9 ms | 0.99x | 1.02x |
| `literal/subtitles_en` | 145.0 ms | 173.8 ms | 204.9 ms | 1.17x | 1.18x |
| `literal/subtitles_ru` | 170.7 ms | 159.3 ms | 203.5 ms | 1.23x | 1.28x |
| `literal_casei/linux` | 871.6 ms | 864.9 ms | 849.6 ms | 0.97x | 0.98x |
| `literal_casei/subtitles_en` | 170.0 ms | 186.8 ms | 309.0 ms | 1.62x | 1.65x |
| `literal_word/linux` | 869.3 ms | 833.0 ms | 845.6 ms | 0.98x | 1.02x |
| `literal_word/subtitles_en` | 146.5 ms | 174.9 ms | 204.3 ms | 1.21x | 1.17x |

</details>

Peak memory, median over the searches:

| Measured | Searches | byteseek before | After | ripgrep |
|---|---:|---:|---:|---:|
| ripgrep's benchsuite: peak heap in memory, searcher included, searched text excluded | 12 | 3 KiB | 3 KiB | 89 KiB |
| ripgrep's benchsuite: peak resident set size of the command-line tools, rg reading without a memory map | 12 | 4,352 KiB | 4,552 KiB | 5,144 KiB |
| ripgrep's benchsuite: peak resident set size printing numbered lines on equal cores, rg reading without a memory map | 12 | 6,704 KiB | 7,008 KiB | 5,376 KiB |

### Sherlock Holmes

Counting lines in two files of 2.4 MB each, both given on the command line. Medians of 32 alternating pairs of runs. Most times after are 0.3 to 0.8 ms longer, and so are most of ripgrep, which did not change: alternating runs of both versions on one of the files took the same time.

| Search | byteseek before | After | ripgrep | vs. ripgrep before | After |
|---|---:|---:|---:|---:|---:|
| `five_holmes_names` | 3.51 ms | 4.05 ms | 4.20 ms | 1.06x | 1.04x |
| `single_holmes_name` | 3.01 ms | 3.81 ms | 3.84 ms | 1.16x | 1.01x |
| `five_holmes_names_ascii_insensitive` | 3.60 ms | 4.19 ms | 6.06 ms | 1.56x | 1.44x |
| `five_holmes_names_whole_word` | 3.27 ms | 4.11 ms | 4.53 ms | 1.24x | 1.10x |
| `five_holmes_names_whole_word_ascii_insensitive` | 3.53 ms | 4.09 ms | 5.97 ms | 1.57x | 1.46x |
| `shared_prefix_names` | 3.74 ms | 4.20 ms | 4.19 ms | 1.06x | 1.00x |
| `dense_common_words` | 5.95 ms | 5.95 ms | 6.54 ms | 1.17x | 1.10x |
| `absent_names` | 3.62 ms | 3.92 ms | 4.23 ms | 1.15x | 1.08x |
| `packed_128_patterns` | 5.07 ms | 5.61 ms | 5.35 ms | 1.01x | 0.95x |
| `automaton_129_patterns` | 3.98 ms | 4.63 ms | 5.64 ms | 1.30x | 1.22x |
| `automaton_129_patterns_ascii_insensitive` | 5.05 ms | 5.57 ms | 11.32 ms | 2.17x | 2.03x |
| `automaton_129_patterns_whole_word` | 4.00 ms | 4.66 ms | 5.67 ms | 1.37x | 1.22x |
| `long_absent_patterns` | 3.55 ms | 4.19 ms | 8.85 ms | 2.37x | 2.12x |

### Reading JSON, YAML, and TOML

`python/benchmarks/parsing_benchmarks.py` on real documents: byteseek against loading the document with the fastest other library and picking the values out in Python. byteseek is usually faster for getting part of a document, and for YAML and TOML. For loading whole JSON documents use orjson, which is 1.25x to 1.54x as fast. byteseek builds Python values through Python's stable interface, so that one build works for every supported version, and that costs time.

#### Where byteseek is slower

- **Get one value:** canada.json — 1.7x slower; github_events.jsonl — 13.5x slower
- **Get many values:** no losses
- **Filter records:** twitter.json — 1.1x slower; github_events.json — 1.5x slower; package-lock.json — 1.9x slower; canada.json — 2.5x slower
- **Load a whole document:** citm_catalog.json (bytes) — 1.3x slower; github_events.jsonl (bytes) — 1.3x slower; github_events.json (bytes) — 1.3x slower; canada.json (bytes) — 1.4x slower; package-lock.json (bytes) — 1.4x slower; twitter.json (bytes) — 1.5x slower; citm_catalog.json (str) — 1.3x slower; github_events.jsonl (str) — 1.3x slower; github_events.json (str) — 1.4x slower; package-lock.json (str) — 1.4x slower; canada.json (str) — 1.4x slower; twitter.json (str) — 1.5x slower
- **Small messages:** small message (bytes) — 1.5x slower; small message (str) — 1.5x slower

#### Get one value

A path to one value, such as `$.search_metadata.count` in `twitter.json`. The other libraries load the document, and Python code picks the value out. In JSON Lines that is the first record, so they stop after one line.

| File | Size | byteseek (ms) | byteseek on one thread (ms) | Fastest other library | Its time (ms) | Result |
|---|---:|---:|---:|---|---:|---|
| uv.lock | 358 KB | **0.145** | 0.150 | rtoml | 1.37 | 9.5x faster |
| Cargo.lock | 293 KB | **0.184** | 0.193 | rtoml | 1.40 | 7.6x faster |
| pyproject.toml | 9.22 KB | **0.00800** | 0.0110 | rtoml | 0.0480 | 5.8x faster |
| workspace-Cargo.toml | 21.1 KB | **0.0260** | 0.0270 | rtoml | 0.147 | 5.6x faster |
| workflow.yaml | 9.66 KB | **0.0190** | 0.0250 | ryaml | 0.0750 | 3.9x faster |
| openapi.yaml | 539 KB | **1.39** | 1.04 | ryaml | 4.72 | 3.4x faster |
| kubernetes.yaml | 1.8 KB | **0.00600** | 0.00800 | ryaml | 0.0190 | 3.0x faster |
| citm_catalog.json | 1.7 MB | **0.819** | 0.794 | orjson | 1.47 | 1.8x faster |
| package-lock.json | 599 KB | **0.389** | 0.391 | orjson | 0.694 | 1.8x faster |
| docker-compose.yaml | 11.3 KB | **0.0510** | 0.0570 | ryaml | 0.0700 | 1.4x faster |
| github_events.json | 65.1 KB | **0.0340** | 0.0400 | orjson | 0.0430 | 1.2x faster |
| twitter.json | 632 KB | **0.499** | 0.494 | orjson | 0.527 | 1.1x faster |
| canada.json | 2.3 MB | 5.99 | 1.64 | orjson | **3.50** | 1.7x slower |
| github_events.jsonl | 5.1 MB | 0.0540 | 0.0550 | msgspec | **0.00400** | 13.5x slower |

#### Get many values

A path with wildcards, such as `$.statuses[*].user.screen_name`, against loading the document and a list comprehension.

| File | Size | byteseek (ms) | byteseek on one thread (ms) | Fastest other library | Its time (ms) | Result |
|---|---:|---:|---:|---|---:|---|
| uv.lock | 358 KB | **0.147** | 0.155 | rtoml | 1.37 | 9.3x faster |
| Cargo.lock | 293 KB | **0.239** | 0.244 | rtoml | 1.42 | 5.9x faster |
| github_events.jsonl | 5.1 MB | **0.709** | 3.36 | orjson | 3.95 | 5.6x faster |
| workspace-Cargo.toml | 21.1 KB | **0.0280** | 0.0320 | rtoml | 0.145 | 5.2x faster |
| pyproject.toml | 9.22 KB | **0.0130** | 0.0180 | rtoml | 0.0460 | 3.7x faster |
| openapi.yaml | 539 KB | **1.43** | 1.10 | ryaml | 4.73 | 3.3x faster |
| kubernetes.yaml | 1.8 KB | **0.00600** | 0.00800 | ryaml | 0.0190 | 3.1x faster |
| workflow.yaml | 9.66 KB | **0.0260** | 0.0310 | ryaml | 0.0810 | 3.1x faster |
| citm_catalog.json | 1.7 MB | **0.617** | 0.608 | orjson | 1.47 | 2.4x faster |
| package-lock.json | 599 KB | **0.370** | 0.368 | orjson | 0.727 | 2.0x faster |
| canada.json | 2.3 MB | **2.29** | 2.22 | orjson | 4.10 | 1.8x faster |
| github_events.json | 65.1 KB | **0.0280** | 0.0340 | orjson | 0.0440 | 1.6x faster |
| twitter.json | 632 KB | **0.387** | 0.379 | orjson | 0.531 | 1.4x faster |
| docker-compose.yaml | 11.3 KB | **0.0520** | 0.0560 | ryaml | 0.0680 | 1.3x faster |

#### Filter records

The objects that satisfy a comparison, such as `$.payload.size > 0` with `objects=True`, against loading the document and a filter in Python that knows where the records are.

| File | Size | byteseek (ms) | byteseek on one thread (ms) | Fastest other library | Its time (ms) | Result |
|---|---:|---:|---:|---|---:|---|
| uv.lock | 358 KB | **0.213** | 0.215 | rtoml | 1.38 | 6.5x faster |
| Cargo.lock | 293 KB | **0.338** | 0.353 | rtoml | 1.47 | 4.3x faster |
| pyproject.toml | 9.22 KB | **0.0140** | 0.0200 | rtoml | 0.0490 | 3.4x faster |
| workflow.yaml | 9.66 KB | **0.0300** | 0.0390 | ryaml | 0.0780 | 2.6x faster |
| openapi.yaml | 539 KB | **2.54** | 2.20 | ryaml | 5.61 | 2.2x faster |
| workspace-Cargo.toml | 21.1 KB | **0.0690** | 0.0780 | rtoml | 0.144 | 2.1x faster |
| kubernetes.yaml | 1.8 KB | **0.0100** | 0.0140 | ryaml | 0.0190 | 1.9x faster |
| docker-compose.yaml | 11.3 KB | **0.0450** | 0.0520 | ryaml | 0.0660 | 1.5x faster |
| github_events.jsonl | 5.1 MB | **3.02** | 6.28 | orjson | 4.31 | 1.4x faster |
| citm_catalog.json | 1.7 MB | **1.23** | 1.24 | orjson | 1.48 | 1.2x faster |
| twitter.json | 632 KB | 0.634 | 0.642 | orjson | **0.555** | 1.1x slower |
| github_events.json | 65.1 KB | 0.0670 | 0.0720 | orjson | **0.0440** | 1.5x slower |
| package-lock.json | 599 KB | 1.29 | 1.30 | orjson | **0.694** | 1.9x slower |
| canada.json | 2.3 MB | 7.31 | 7.42 | orjson | **2.87** | 2.5x slower |

#### Load a whole document

`byteseek.loads` against the other libraries' loaders, from `bytes`.

| File | Size | byteseek (ms) | byteseek on one thread (ms) | Fastest other library | Its time (ms) | Result |
|---|---:|---:|---:|---|---:|---|
| uv.lock | 358 KB | **0.342** | 0.369 | rtoml | 1.36 | 4.0x faster |
| Cargo.lock | 293 KB | **0.445** | 0.497 | rtoml | 1.34 | 3.0x faster |
| pyproject.toml | 9.22 KB | **0.0160** | 0.0220 | rtoml | 0.0450 | 2.8x faster |
| workspace-Cargo.toml | 21.1 KB | **0.0570** | 0.0620 | rtoml | 0.144 | 2.5x faster |
| kubernetes.yaml | 1.8 KB | **0.00800** | 0.0120 | ryaml | 0.0180 | 2.1x faster |
| workflow.yaml | 9.66 KB | **0.0360** | 0.0430 | ryaml | 0.0790 | 2.2x faster |
| openapi.yaml | 539 KB | **2.14** | 2.18 | ryaml | 4.69 | 2.2x faster |
| docker-compose.yaml | 11.3 KB | **0.0580** | 0.0690 | ryaml | 0.0700 | 1.2x faster |
| citm_catalog.json | 1.7 MB | 1.61 | 1.64 | orjson | **1.29** | 1.3x slower |
| github_events.jsonl | 5.1 MB | 6.84 | 6.99 | msgspec | **5.27** | 1.3x slower |
| github_events.json | 65.1 KB | 0.0680 | 0.0700 | orjson | **0.0510** | 1.3x slower |
| canada.json | 2.3 MB | 3.89 | 3.95 | orjson | **2.77** | 1.4x slower |
| package-lock.json | 599 KB | 0.870 | 0.951 | orjson | **0.611** | 1.4x slower |
| twitter.json | 632 KB | 0.816 | 0.878 | orjson | **0.531** | 1.5x slower |

`str` input uses the string loader and is also benchmarked and printed; the largest absolute byteseek difference was github_events.jsonl (6.84 ms for bytes versus 9.05 ms for `str`).

#### Small messages

`loads` for one JSON message of 526 bytes.

| File | Size | byteseek (µs) | byteseek on one thread (µs) | Fastest other library | Its time (µs) | Result |
|---|---:|---:|---:|---|---:|---|
| small message (bytes) | 526 B | 1.13 | 1.13 | msgspec | **0.748** | 1.5x slower |
| small message (str) | 526 B | 1.12 | 1.14 | msgspec | **0.742** | 1.5x slower |

#### How it was measured

On the M5 Ultra with commit `a86256a` and Python 3.13.17: medians of 20 rounds in which the libraries take turns, with every result checked against byteseek's. Compared were `json`, orjson 3.13.0, msgspec 0.23.0, ujson 6.1.0, and pysimdjson 8.0.0 for JSON; PyYAML 6.0.5 with libyaml, ruamel.yaml 0.19.1, ryaml 0.6.1, and msgspec for YAML; and `tomllib`, tomli 2.5.0, rtoml 0.14.0, and msgspec for TOML. msgspec had no types to decode into, which makes it faster. pysimdjson was built from source with `-O3`, as its published wheel is much slower. JSON Lines are read line by line.

## Not Measured

- `v0.1.1` on real files: ripgrep's benchsuite, the Sherlock Holmes texts, and the large real files.
- PR #2 on real files with an M3 Pro.
- Linux and Windows.

## Running Them

```sh
cargo bench                                                 # everything that needs no download
BYTESEEK_BENCHSUITE_DIR=<directory> cargo bench --bench ripgrep_benchsuite
BYTESEEK_HOLMES_MEMOIRS=<834-0.txt> cargo bench --bench holmes_comparison
python python/benchmarks/parsing_benchmarks.py --data-dir <directory>  # skips files that are missing
```

The files at the top of those two benchmarks say where to get the data.
