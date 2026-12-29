# Benchmarks

## Charts

The charts, like the one in the README, were measured on an Apple M3 Pro with an earlier version. The tables below them were measured on another machine, so the two can't be compared.

### vs. ripgrep (CLI only)

![](docs/cli_speedup-light.min.svg)
![](docs/cli_timings-light.min.svg)

### vs. Python

![](docs/python_speedup-light.min.svg)
![](docs/python_timings-light.min.svg)

## System

| | |
|---|---|
| Machine | Mac, Apple M5 Ultra: 30 cores (10 Super, 20 Performance), 96 GB of memory |
| System | macOS 27.3 (26C62), arm64, on AC power |
| Rust | 1.100.1, `release` profile (`lto = "fat"`, one codegen unit), no `RUSTFLAGS` |
| ripgrep | 16.0.0 (rev 669cb4c755) |
| Python | 3.13.17; pyahocorasick 2.3.1, orjson 3.13.0, rtoml 0.14.0, PyYAML 6.0.5 |
| Date | December 28, 2026 |

**Before** is commit `a35eb76`, and **after** is the version that this file was committed with. The suites `search_bench`, `structured_bench` and `generalization_bench`, the large real files and the Python comparison were measured with that version. The others were measured with `e8ab98c`, the commit before it, which differs only in JSON and boolean searches. "Speedup" is the time before by the time after: above 1x is faster. Speedups from 1.2x and slowdowns over 5% are in bold.

## Large Real Files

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

## Known Slowdowns

23 of the 141 library benchmarks are more than 5% slower than before:

- **Boolean line counts:** the lines of this synthetic log often have the terms looked for. Finding the lines instead of counting them is several times faster than before.
- **TOML values:** a search first looks for escapes in the whole file, which could hide a value.
- **JSON:** a search checks that the document is one complete value, to find torn records and several values in one file. Values with escapes are also decoded to be matched as they read.

| Benchmark | Before | After | Speedup |
|---|---:|---:|---:|
| `boolean_queries/boolean_complex_line_count/120000` | 175.3 µs | 285.1 µs | **0.61x** |
| `structured_toml_find/value/10000` | 313.5 µs | 424.9 µs | **0.74x** |
| `generalization/json_string_heavy/value` | 362.3 µs | 446.2 µs | **0.81x** |
| `generalization/json_string_heavy/path_value_miss` | 147.0 µs | 178.2 µs | **0.82x** |
| `boolean_queries/boolean_and_line_count/120000` | 60.3 µs | 70.5 µs | **0.86x** |
| `structured_json_lines/find_lines/10000` | 53.1 µs | 61.9 µs | **0.86x** |
| `generalization/yaml_sections/value` | 328.7 µs | 377.4 µs | **0.87x** |
| `structured_json_lines/find_lines/1000` | 37.3 µs | 42.0 µs | **0.89x** |
| `approximate_single_pattern/sensitive_logs/20000` | 72.9 µs | 81.9 µs | **0.89x** |
| `boolean_queries/boolean_complex_line_count/20000` | 53.7 µs | 59.4 µs | **0.90x** |
| `structured_toml_find/value/1000` | 147.0 µs | 160.8 µs | **0.91x** |
| `structured_json_find/path_value/1000` | 22.0 µs | 23.8 µs | **0.92x** |
| `generalization/json_string_heavy/predicate` | 311.2 µs | 335.0 µs | **0.93x** |
| `reporting_renderers/exact_pattern_table` | 73 ns | 79 ns | **0.93x** |
| `approach_comparison_single_thread_in_memory/byteseek/multi_ascii_insensitive/20000` | 138.5 µs | 148.3 µs | **0.93x** |
| `approach_comparison_single_thread_in_memory/byteseek/multi_sensitive/20000` | 106.8 µs | 114.1 µs | **0.94x** |
| `approach_comparison_single_thread_in_memory/byteseek/multi_sensitive/120000` | 620.8 µs | 662.8 µs | **0.94x** |
| `approach_comparison_single_thread_in_memory/byteseek/multi_ascii_insensitive/120000` | 817.2 µs | 868.7 µs | **0.94x** |
| `approach_comparison_single_thread_in_memory/byteseek/single_ascii_insensitive/120000` | 307.9 µs | 326.0 µs | **0.94x** |
| `approximate_single_pattern/ascii_insensitive_logs/20000` | 62.9 µs | 66.5 µs | **0.95x** |
| `approach_comparison_single_thread_in_memory/byteseek/single_sensitive/120000` | 229.2 µs | 241.8 µs | **0.95x** |
| `approach_comparison_single_thread_in_memory/byteseek/single_ascii_insensitive/20000` | 51.2 µs | 54.0 µs | **0.95x** |
| `structured_json_find/path/1000` | 42.1 µs | 44.3 µs | **0.95x** |

## Library

All 141 [Criterion](https://github.com/bheisler/criterion.rs) benchmarks of the library, in memory unless their name says otherwise. Each time is the lower median of two alternating runs.

| Suite | Benchmarks | Mean speedup | At least 1.2x faster | Over 5% slower |
|---|---:|---:|---:|---:|
| `search_bench` | 28 | 1.21x | 4 | 3 |
| `approximate_bench` | 12 | 1.02x | 1 | 2 |
| `structured_bench` | 46 | 1.03x | 4 | 6 |
| `generalization_bench` | 7 | 0.92x | 0 | 4 |
| `reporting_bench` | 14 | 0.99x | 0 | 1 |
| `file_traversal_bench` | 10 | 1.00x | 0 | 0 |
| `approach_comparison` | 24 | 0.98x | 0 | 7 |

<details>
<summary><code>search_bench</code></summary>

| Benchmark | Before | After | Speedup |
|---|---:|---:|---:|
| `boolean_queries/baseline_and_union_line_count/20000` | 43.4 µs | 38.3 µs | 1.13x |
| `boolean_queries/baseline_and_union_line_count/120000` | 75.5 µs | 68.7 µs | 1.10x |
| `boolean_queries/baseline_complex_union_line_count/20000` | 48.7 µs | 47.7 µs | 1.02x |
| `boolean_queries/baseline_complex_union_line_count/120000` | 197.9 µs | 190.4 µs | 1.04x |
| `boolean_queries/boolean_and_find_lines/20000` | 236.0 µs | 83.7 µs | **2.82x** |
| `boolean_queries/boolean_and_find_lines/120000` | 1.34 ms | 104.8 µs | **12.8x** |
| `boolean_queries/boolean_and_line_count/20000` | 39.5 µs | 37.0 µs | 1.07x |
| `boolean_queries/boolean_and_line_count/120000` | 60.3 µs | 70.5 µs | **0.86x** |
| `boolean_queries/boolean_complex_find_lines/20000` | 605.5 µs | 306.1 µs | **1.98x** |
| `boolean_queries/boolean_complex_find_lines/120000` | 3.15 ms | 868.3 µs | **3.63x** |
| `boolean_queries/boolean_complex_line_count/20000` | 53.7 µs | 59.4 µs | **0.90x** |
| `boolean_queries/boolean_complex_line_count/120000` | 175.3 µs | 285.1 µs | **0.61x** |
| `count_without_materialization/multi_direct` | 11.2 µs | 11.2 µs | 1.01x |
| `count_without_materialization/multi_materialized_baseline` | 13.2 µs | 13.1 µs | 1.01x |
| `count_without_materialization/single_direct` | 4.54 µs | 4.55 µs | 1.00x |
| `count_without_materialization/single_materialized_baseline` | 5.07 µs | 5.05 µs | 1.00x |
| `dna_like/multi_pattern/250000` | 93.3 µs | 92.7 µs | 1.01x |
| `dna_like/multi_pattern/1000000` | 99.5 µs | 102.2 µs | 0.97x |
| `dna_like/single_pattern/250000` | 11.6 µs | 11.6 µs | 1.00x |
| `dna_like/single_pattern/1000000` | 49.6 µs | 45.6 µs | 1.09x |
| `multi_pattern/source_code_tokens` | 126.1 µs | 121.6 µs | 1.04x |
| `overlap_and_lines/line_auto_dispatch` | 422.3 µs | 421.4 µs | 1.00x |
| `overlap_and_lines/line_parallel` | 420.4 µs | 421.0 µs | 1.00x |
| `overlap_and_lines/overlap_heavy` | 248.6 µs | 246.8 µs | 1.01x |
| `single_pattern/ascii_insensitive_logs/2000` | 4.67 µs | 4.67 µs | 1.00x |
| `single_pattern/ascii_insensitive_logs/20000` | 74.2 µs | 70.6 µs | 1.05x |
| `single_pattern/sensitive_logs/2000` | 5.44 µs | 5.46 µs | 1.00x |
| `single_pattern/sensitive_logs/20000` | 74.6 µs | 67.5 µs | 1.10x |

</details>

<details>
<summary><code>approximate_bench</code></summary>

| Benchmark | Before | After | Speedup |
|---|---:|---:|---:|
| `approximate_dna_like/multi_pattern/250000` | 183.6 µs | 179.1 µs | 1.02x |
| `approximate_dna_like/multi_pattern/1000000` | 409.3 µs | 394.3 µs | 1.04x |
| `approximate_dna_like/single_pattern/250000` | 102.2 µs | 97.4 µs | 1.05x |
| `approximate_dna_like/single_pattern/1000000` | 107.5 µs | 86.0 µs | **1.25x** |
| `approximate_multi_pattern/source_code_tokens` | 220.1 µs | 220.7 µs | 1.00x |
| `approximate_overlap_and_lines/line_find_lines` | 310.5 µs | 303.2 µs | 1.02x |
| `approximate_overlap_and_lines/line_parallel_api_sequential_fallback` | 311.0 µs | 302.8 µs | 1.03x |
| `approximate_overlap_and_lines/overlap_heavy` | 387.0 µs | 371.1 µs | 1.04x |
| `approximate_single_pattern/ascii_insensitive_logs/2000` | 15.3 µs | 15.3 µs | 1.00x |
| `approximate_single_pattern/ascii_insensitive_logs/20000` | 62.9 µs | 66.5 µs | **0.95x** |
| `approximate_single_pattern/sensitive_logs/2000` | 20.2 µs | 20.9 µs | 0.97x |
| `approximate_single_pattern/sensitive_logs/20000` | 72.9 µs | 81.9 µs | **0.89x** |

</details>

<details>
<summary><code>structured_bench</code></summary>

| Benchmark | Before | After | Speedup |
|---|---:|---:|---:|
| `structured_json_find/path/1000` | 42.1 µs | 44.3 µs | **0.95x** |
| `structured_json_find/path/10000` | 174.4 µs | 180.3 µs | 0.97x |
| `structured_json_find/path_value/1000` | 22.0 µs | 23.8 µs | **0.92x** |
| `structured_json_find/path_value/10000` | 54.7 µs | 52.9 µs | 1.03x |
| `structured_json_find/value/1000` | 123.1 µs | 124.5 µs | 0.99x |
| `structured_json_find/value/10000` | 278.9 µs | 279.6 µs | 1.00x |
| `structured_json_lines/find_lines/1000` | 37.3 µs | 42.0 µs | **0.89x** |
| `structured_json_lines/find_lines/10000` | 53.1 µs | 61.9 µs | **0.86x** |
| `structured_json_predicates/cross_field/1000` | 161.2 µs | 166.2 µs | 0.97x |
| `structured_json_predicates/cross_field/10000` | 510.4 µs | 501.7 µs | 1.02x |
| `structured_json_predicates/datetime/1000` | 187.8 µs | 192.8 µs | 0.97x |
| `structured_json_predicates/datetime/10000` | 679.5 µs | 684.4 µs | 0.99x |
| `structured_json_predicates/numeric/1000` | 177.1 µs | 178.1 µs | 0.99x |
| `structured_json_predicates/numeric/10000` | 668.0 µs | 669.6 µs | 1.00x |
| `structured_path_limits/path_limit_1` | 47.9 µs | 49.8 µs | 0.96x |
| `structured_path_limits/path_unlimited_baseline` | 283.3 µs | 297.2 µs | 0.95x |
| `structured_path_limits/value_limit_1` | 49.2 µs | 48.8 µs | 1.01x |
| `structured_path_limits/value_unlimited_baseline` | 261.5 µs | 267.9 µs | 0.98x |
| `structured_toml_find/path/1000` | 6.62 µs | 6.58 µs | 1.01x |
| `structured_toml_find/path/10000` | 6.29 µs | 6.53 µs | 0.96x |
| `structured_toml_find/path_value/1000` | 364 ns | 368 ns | 0.99x |
| `structured_toml_find/path_value/10000` | 360 ns | 367 ns | 0.98x |
| `structured_toml_find/value/1000` | 147.0 µs | 160.8 µs | **0.91x** |
| `structured_toml_find/value/10000` | 313.5 µs | 424.9 µs | **0.74x** |
| `structured_toml_lines/find_lines/1000` | 538 ns | 543 ns | 0.99x |
| `structured_toml_lines/find_lines/10000` | 536 ns | 540 ns | 0.99x |
| `structured_toml_predicates/cross_field/1000` | 190.2 µs | 187.8 µs | 1.01x |
| `structured_toml_predicates/cross_field/10000` | 485.4 µs | 489.3 µs | 0.99x |
| `structured_toml_predicates/datetime/1000` | 231.8 µs | 230.7 µs | 1.00x |
| `structured_toml_predicates/datetime/10000` | 648.7 µs | 662.0 µs | 0.98x |
| `structured_toml_predicates/numeric/1000` | 223.0 µs | 219.6 µs | 1.02x |
| `structured_toml_predicates/numeric/10000` | 640.1 µs | 655.4 µs | 0.98x |
| `structured_yaml_find/path/1000` | 16.0 µs | 14.0 µs | 1.14x |
| `structured_yaml_find/path/10000` | 103.4 µs | 48.4 µs | **2.14x** |
| `structured_yaml_find/path_value/1000` | 5.43 µs | 3.64 µs | **1.49x** |
| `structured_yaml_find/path_value/10000` | 37.1 µs | 38.3 µs | 0.97x |
| `structured_yaml_find/value/1000` | 119.0 µs | 112.5 µs | 1.06x |
| `structured_yaml_find/value/10000` | 363.4 µs | 377.0 µs | 0.96x |
| `structured_yaml_lines/find_lines/1000` | 5.29 µs | 3.67 µs | **1.44x** |
| `structured_yaml_lines/find_lines/10000` | 39.7 µs | 38.5 µs | 1.03x |
| `structured_yaml_predicates/cross_field/1000` | 112.7 µs | 94.8 µs | 1.19x |
| `structured_yaml_predicates/cross_field/10000` | 386.6 µs | 298.1 µs | **1.30x** |
| `structured_yaml_predicates/datetime/1000` | 190.5 µs | 187.7 µs | 1.02x |
| `structured_yaml_predicates/datetime/10000` | 645.4 µs | 620.5 µs | 1.04x |
| `structured_yaml_predicates/numeric/1000` | 180.2 µs | 177.7 µs | 1.01x |
| `structured_yaml_predicates/numeric/10000` | 650.1 µs | 611.5 µs | 1.06x |

</details>

<details>
<summary><code>generalization_bench</code></summary>

| Benchmark | Before | After | Speedup |
|---|---:|---:|---:|
| `generalization/json_nested_keys/predicate` | 357.1 µs | 367.9 µs | 0.97x |
| `generalization/json_nested_keys/value` | 300.6 µs | 304.5 µs | 0.99x |
| `generalization/json_string_heavy/path_value_miss` | 147.0 µs | 178.2 µs | **0.82x** |
| `generalization/json_string_heavy/predicate` | 311.2 µs | 335.0 µs | **0.93x** |
| `generalization/json_string_heavy/value` | 362.3 µs | 446.2 µs | **0.81x** |
| `generalization/yaml_sections/predicate` | 392.7 µs | 376.3 µs | 1.04x |
| `generalization/yaml_sections/value` | 328.7 µs | 377.4 µs | **0.87x** |

</details>

<details>
<summary><code>reporting_bench</code></summary>

| Benchmark | Before | After | Speedup |
|---|---:|---:|---:|
| `reporting_exact_generation/search_only/288` | 3.70 ms | 3.73 ms | 0.99x |
| `reporting_exact_generation/search_plus_report/288` | 3.84 ms | 3.82 ms | 1.01x |
| `reporting_renderers/exact_directory_density` | 29 ns | 29 ns | 0.98x |
| `reporting_renderers/exact_pattern_table` | 73 ns | 79 ns | **0.93x** |
| `reporting_renderers/exact_summary` | 24 ns | 24 ns | 0.99x |
| `reporting_renderers/exact_top_files_table` | 294 ns | 285 ns | 1.03x |
| `reporting_renderers/structured_directory_density` | 27 ns | 27 ns | 0.99x |
| `reporting_renderers/structured_path_table` | 63 ns | 61 ns | 1.03x |
| `reporting_renderers/structured_pattern_table` | 104 ns | 108 ns | 0.96x |
| `reporting_renderers/structured_summary` | 23 ns | 23 ns | 1.02x |
| `reporting_renderers/structured_top_files_table` | 272 ns | 266 ns | 1.02x |
| `reporting_renderers/structured_value_table` | 59 ns | 60 ns | 0.99x |
| `reporting_structured_generation/search_only/192` | 2.66 ms | 2.72 ms | 0.98x |
| `reporting_structured_generation/search_plus_report/192` | 2.75 ms | 2.87 ms | 0.96x |

</details>

<details>
<summary><code>file_traversal_bench</code></summary>

| Benchmark | Before | After | Speedup |
|---|---:|---:|---:|
| `file_traversal_approximate/ignore_gitignore/49` | 2.30 ms | 2.31 ms | 0.99x |
| `file_traversal_approximate/respect_gitignore/24` | 1.20 ms | 1.21 ms | 0.99x |
| `file_traversal_exact/ignore_gitignore/49` | 2.30 ms | 2.32 ms | 0.99x |
| `file_traversal_exact/respect_gitignore/24` | 1.20 ms | 1.21 ms | 0.99x |
| `file_traversal_structured_json/ignore_gitignore/49` | 2.09 ms | 2.07 ms | 1.01x |
| `file_traversal_structured_json/respect_gitignore/24` | 1.21 ms | 1.21 ms | 1.00x |
| `file_traversal_structured_toml/ignore_gitignore/49` | 2.08 ms | 2.09 ms | 0.99x |
| `file_traversal_structured_toml/respect_gitignore/24` | 1.21 ms | 1.23 ms | 0.99x |
| `file_traversal_structured_yaml/ignore_gitignore/49` | 2.08 ms | 2.09 ms | 0.99x |
| `file_traversal_structured_yaml/respect_gitignore/24` | 1.22 ms | 1.21 ms | 1.01x |

</details>

<details>
<summary><code>approach_comparison</code></summary>

| Benchmark | Before | After | Speedup |
|---|---:|---:|---:|
| `approach_comparison_single_thread_in_memory/byteseek/multi_ascii_insensitive/20000` | 138.5 µs | 148.3 µs | **0.93x** |
| `approach_comparison_single_thread_in_memory/byteseek/multi_ascii_insensitive/120000` | 817.2 µs | 868.7 µs | **0.94x** |
| `approach_comparison_single_thread_in_memory/byteseek/multi_sensitive/20000` | 106.8 µs | 114.1 µs | **0.94x** |
| `approach_comparison_single_thread_in_memory/byteseek/multi_sensitive/120000` | 620.8 µs | 662.8 µs | **0.94x** |
| `approach_comparison_single_thread_in_memory/byteseek/single_ascii_insensitive/20000` | 51.2 µs | 54.0 µs | **0.95x** |
| `approach_comparison_single_thread_in_memory/byteseek/single_ascii_insensitive/120000` | 307.9 µs | 326.0 µs | **0.94x** |
| `approach_comparison_single_thread_in_memory/byteseek/single_sensitive/20000` | 35.8 µs | 37.5 µs | 0.95x |
| `approach_comparison_single_thread_in_memory/byteseek/single_sensitive/120000` | 229.2 µs | 241.8 µs | **0.95x** |
| `approach_comparison_single_thread_in_memory/grep_regex/multi_ascii_insensitive/20000` | 1.13 ms | 1.16 ms | 0.98x |
| `approach_comparison_single_thread_in_memory/grep_regex/multi_ascii_insensitive/120000` | 6.96 ms | 7.05 ms | 0.99x |
| `approach_comparison_single_thread_in_memory/grep_regex/multi_sensitive/20000` | 391.1 µs | 381.7 µs | 1.02x |
| `approach_comparison_single_thread_in_memory/grep_regex/multi_sensitive/120000` | 2.35 ms | 2.34 ms | 1.01x |
| `approach_comparison_single_thread_in_memory/grep_regex/single_ascii_insensitive/20000` | 483.3 µs | 487.5 µs | 0.99x |
| `approach_comparison_single_thread_in_memory/grep_regex/single_ascii_insensitive/120000` | 3.02 ms | 2.98 ms | 1.01x |
| `approach_comparison_single_thread_in_memory/grep_regex/single_sensitive/20000` | 265.2 µs | 259.3 µs | 1.02x |
| `approach_comparison_single_thread_in_memory/grep_regex/single_sensitive/120000` | 1.60 ms | 1.58 ms | 1.01x |
| `approach_comparison_single_thread_in_memory/std_pipeline/multi_ascii_insensitive/20000` | 2.50 ms | 2.49 ms | 1.00x |
| `approach_comparison_single_thread_in_memory/std_pipeline/multi_ascii_insensitive/120000` | 15.2 ms | 15.2 ms | 1.00x |
| `approach_comparison_single_thread_in_memory/std_pipeline/multi_sensitive/20000` | 458.9 µs | 474.3 µs | 0.97x |
| `approach_comparison_single_thread_in_memory/std_pipeline/multi_sensitive/120000` | 2.76 ms | 2.81 ms | 0.98x |
| `approach_comparison_single_thread_in_memory/std_pipeline/single_ascii_insensitive/20000` | 946.5 µs | 973.6 µs | 0.97x |
| `approach_comparison_single_thread_in_memory/std_pipeline/single_ascii_insensitive/120000` | 6.03 ms | 5.88 ms | 1.03x |
| `approach_comparison_single_thread_in_memory/std_pipeline/single_sensitive/20000` | 250.4 µs | 258.9 µs | 0.97x |
| `approach_comparison_single_thread_in_memory/std_pipeline/single_sensitive/120000` | 1.52 ms | 1.56 ms | 0.98x |

</details>

## vs. ripgrep

The same search by both tools. "vs. ripgrep" is ripgrep's time by byteseek's in the same run: above 1x, byteseek is faster. The runs before and after were not alternated, and ripgrep itself differed by up to 20% between them, so compare the ratios rather than the times.

| Group | Searches | Mean vs. ripgrep before | After | Range after | Slower than ripgrep |
|---|---:|---:|---:|---:|---:|
| Synthetic logs, libraries in memory, one thread | 20 | 3.46x | 3.26x | 1.49x to 12.0x | 0 |
| Synthetic logs, command line, counts, one thread | 15 | 1.70x | 1.55x | 1.07x to 2.74x | 0 |
| Synthetic logs, command line, numbered lines, one thread | 15 | 1.41x | 1.40x | 1.03x to 2.22x | 0 |
| ripgrep's benchsuite, libraries in memory, one thread | 12 | 1.97x | 1.97x | 1.05x to 11.2x | 0 |
| ripgrep's benchsuite, command line, counts, one thread | 12 | 1.54x | 1.48x | 0.90x to 5.57x | 1 |
| ripgrep's benchsuite, command line, its own method | 12 | 1.34x | 1.35x | 0.98x to 5.32x | 1 |

<details>
<summary>Synthetic logs, libraries in memory, one thread</summary>

| Search | byteseek before | After | ripgrep | vs. ripgrep before | After |
|---|---:|---:|---:|---:|---:|
| `eight_sensitive/120000` | 1.16 ms | 1.25 ms | 2.68 ms | 2.29x | 2.14x |
| `eight_sensitive/20000` | 256.9 µs | 300.0 µs | 447.2 µs | 1.74x | 1.49x |
| `multi_ascii_insensitive/120000` | 819.1 µs | 875.1 µs | 5.23 ms | 6.38x | 5.98x |
| `multi_ascii_insensitive/20000` | 140.9 µs | 149.4 µs | 862.9 µs | 6.24x | 5.78x |
| `multi_sensitive/120000` | 624.4 µs | 668.5 µs | 1.77 ms | 2.80x | 2.64x |
| `multi_sensitive/20000` | 108.4 µs | 114.9 µs | 297.7 µs | 2.78x | 2.59x |
| `single_ascii_insensitive/120000` | 315.4 µs | 343.1 µs | 1.53 ms | 4.85x | 4.47x |
| `single_ascii_insensitive/20000` | 51.7 µs | 54.1 µs | 244.0 µs | 4.79x | 4.51x |
| `single_sensitive/120000` | 241.2 µs | 273.4 µs | 466.3 µs | 1.95x | 1.71x |
| `single_sensitive/20000` | 35.9 µs | 38.1 µs | 73.8 µs | 2.09x | 1.94x |
| `six_sensitive/120000` | 882.3 µs | 937.9 µs | 2.22 ms | 2.51x | 2.37x |
| `six_sensitive/20000` | 145.1 µs | 155.9 µs | 370.4 µs | 2.57x | 2.38x |
| `six_shared_prefix_sensitive/120000` | 903.0 µs | 943.9 µs | 1.66 ms | 1.82x | 1.76x |
| `six_shared_prefix_sensitive/20000` | 164.8 µs | 168.7 µs | 275.0 µs | 1.68x | 1.63x |
| `sparse_multi_ascii_insensitive/120000` | 436.6 µs | 455.1 µs | 5.14 ms | 11.6x | 11.3x |
| `sparse_multi_ascii_insensitive/20000` | 67.9 µs | 72.3 µs | 865.0 µs | 12.8x | 12.0x |
| `sparse_single_sensitive/120000` | 264.9 µs | 278.0 µs | 417.2 µs | 1.55x | 1.50x |
| `sparse_single_sensitive/20000` | 37.4 µs | 38.5 µs | 64.8 µs | 1.71x | 1.68x |
| `sparse_six_ascii_insensitive/120000` | 643.2 µs | 665.4 µs | 5.26 ms | 8.09x | 7.91x |
| `sparse_six_ascii_insensitive/20000` | 104.3 µs | 109.1 µs | 890.3 µs | 8.41x | 8.16x |

</details>

<details>
<summary>Synthetic logs, command line, counts, one thread</summary>

| Search | byteseek before | After | ripgrep | vs. ripgrep before | After |
|---|---:|---:|---:|---:|---:|
| `eight_sensitive/120000` | 4.40 ms | 4.73 ms | 7.41 ms | 1.55x | 1.57x |
| `multi_ascii_insensitive/120000` | 4.21 ms | 4.65 ms | 9.94 ms | 2.15x | 2.14x |
| `multi_sensitive/120000` | 3.14 ms | 4.64 ms | 6.21 ms | 1.77x | 1.34x |
| `single_ascii_insensitive/120000` | 3.00 ms | 3.74 ms | 6.18 ms | 1.91x | 1.65x |
| `single_sensitive/120000` | 2.89 ms | 4.05 ms | 4.96 ms | 1.41x | 1.22x |
| `six_sensitive/120000` | 3.87 ms | 4.32 ms | 6.44 ms | 1.59x | 1.49x |
| `six_shared_prefix_sensitive/120000` | 3.63 ms | 4.32 ms | 6.07 ms | 1.63x | 1.40x |
| `sparse_multi_ascii_insensitive/120000` | 3.54 ms | 3.52 ms | 9.64 ms | 2.61x | 2.74x |
| `sparse_single_sensitive/120000` | 3.32 ms | 3.55 ms | 4.58 ms | 1.17x | 1.29x |
| `sparse_six_ascii_insensitive/120000` | 3.38 ms | 4.22 ms | 10.2 ms | 2.84x | 2.42x |
| `utf8_multi/utf8` | 3.11 ms | 4.00 ms | 6.08 ms | 1.78x | 1.52x |
| `utf8_multi_ascii_insensitive/utf8` | 10.9 ms | 11.2 ms | 12.0 ms | 1.04x | 1.07x |
| `utf8_multi_whole_word/utf8` | 3.15 ms | 3.96 ms | 6.70 ms | 2.19x | 1.69x |
| `utf8_single/utf8` | 2.94 ms | 3.08 ms | 4.00 ms | 1.44x | 1.30x |
| `utf8_single_ascii/utf8` | 2.92 ms | 3.82 ms | 4.67 ms | 1.35x | 1.22x |

</details>

<details>
<summary>Synthetic logs, command line, numbered lines, one thread</summary>

| Search | byteseek before | After | ripgrep | vs. ripgrep before | After |
|---|---:|---:|---:|---:|---:|
| `eight_sensitive/120000` | 9.75 ms | 10.4 ms | 12.6 ms | 1.26x | 1.21x |
| `multi_ascii_insensitive/120000` | 8.76 ms | 8.76 ms | 15.6 ms | 1.75x | 1.79x |
| `multi_sensitive/120000` | 6.24 ms | 6.53 ms | 8.59 ms | 1.35x | 1.31x |
| `single_ascii_insensitive/120000` | 5.38 ms | 5.70 ms | 7.85 ms | 1.48x | 1.38x |
| `single_sensitive/120000` | 4.82 ms | 4.88 ms | 5.73 ms | 1.17x | 1.18x |
| `six_sensitive/120000` | 7.61 ms | 8.56 ms | 10.3 ms | 1.35x | 1.21x |
| `six_shared_prefix_sensitive/120000` | 6.13 ms | 6.48 ms | 7.60 ms | 1.28x | 1.17x |
| `sparse_multi_ascii_insensitive/120000` | 3.86 ms | 4.56 ms | 10.1 ms | 2.50x | 2.22x |
| `sparse_single_sensitive/120000` | 3.68 ms | 3.87 ms | 5.15 ms | 1.19x | 1.33x |
| `sparse_six_ascii_insensitive/120000` | 4.67 ms | 5.31 ms | 10.9 ms | 2.22x | 2.06x |
| `utf8_multi/utf8` | 4.20 ms | 3.79 ms | 6.45 ms | 1.40x | 1.70x |
| `utf8_multi_ascii_insensitive/utf8` | 11.8 ms | 12.0 ms | 12.4 ms | 1.04x | 1.03x |
| `utf8_multi_whole_word/utf8` | 4.42 ms | 4.33 ms | 6.98 ms | 1.57x | 1.61x |
| `utf8_single/utf8` | 3.67 ms | 3.66 ms | 4.73 ms | 1.12x | 1.29x |
| `utf8_single_ascii/utf8` | 3.87 ms | 4.21 ms | 4.36 ms | 1.17x | 1.04x |

</details>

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

### Peak Memory

Median over the searches of each group.

| Measured | Searches | byteseek before | After | ripgrep |
|---|---:|---:|---:|---:|
| Synthetic logs: peak heap in memory, searcher included, searched text excluded | 20 | 4 KiB | 5 KiB | 90 KiB |
| Synthetic logs: peak resident set size of the command-line tools, rg reading without a memory map | 10 | 4,440 KiB | 4,672 KiB | 5,080 KiB |
| ripgrep's benchsuite: peak heap in memory, searcher included, searched text excluded | 12 | 3 KiB | 3 KiB | 89 KiB |
| ripgrep's benchsuite: peak resident set size of the command-line tools, rg reading without a memory map | 12 | 4,352 KiB | 4,552 KiB | 5,144 KiB |
| ripgrep's benchsuite: peak resident set size printing numbered lines on equal cores, rg reading without a memory map | 12 | 6,704 KiB | 7,008 KiB | 5,376 KiB |

## vs. Python

`python/benchmarks/compare_benchmarks.py` with one thread: the Python bindings against the usual Python packages for the same task, on synthetic data. Lower median of two runs.

| Task | Python | byteseek before | After | Python time | vs. Python |
|---|---|---:|---:|---:|---:|
| `single_pattern/sensitive_logs/2000` | re | 27.6 µs | 28.5 µs | 49.7 µs | 1.75x |
| `single_pattern/ascii_insensitive_logs/2000` | re | 26.6 µs | 27.0 µs | 136.2 µs | 5.05x |
| `single_pattern/sensitive_logs/20000` | re | 341.7 µs | 353.5 µs | 566.8 µs | 1.60x |
| `single_pattern/ascii_insensitive_logs/20000` | re | 330.6 µs | 359.8 µs | 1.46 ms | 4.07x |
| `multi_pattern/source_code_tokens` | re | 1.90 ms | 1.97 ms | 26.5 ms | 13.5x |
| `multi_pattern/source_code_tokens` | pyahocorasick | 1.90 ms | 1.97 ms | 4.33 ms | 2.20x |
| `dna_like/single_pattern/250000` | re | 13.6 µs | 14.1 µs | 411.2 µs | 29.1x |
| `dna_like/multi_pattern/250000` | re | 403.8 µs | 434.9 µs | 7.78 ms | 17.9x |
| `dna_like/multi_pattern/250000` | pyahocorasick | 403.8 µs | 434.9 µs | 2.36 ms | 5.42x |
| `dna_like/single_pattern/1000000` | re | 56.1 µs | 58.4 µs | 2.03 ms | 34.7x |
| `dna_like/multi_pattern/1000000` | re | 1.68 ms | 1.72 ms | 31.3 ms | 18.2x |
| `dna_like/multi_pattern/1000000` | pyahocorasick | 1.68 ms | 1.72 ms | 9.54 ms | 5.54x |
| `overlap_and_lines/overlap_heavy` | re | 21.5 ms | 20.9 ms | 27.8 ms | 1.33x |
| `overlap_and_lines/overlap_heavy` | pyahocorasick | 21.5 ms | 20.9 ms | 18.1 ms | 0.87x |
| `overlap_and_lines/line_auto_dispatch` | re | 37.0 ms | 30.3 ms | 194.6 ms | 6.43x |
| `overlap_and_lines/line_auto_dispatch` | pyahocorasick | 37.0 ms | 30.3 ms | 70.6 ms | 2.33x |
| `overlap_and_lines/line_parallel_workflow/1_workers` | re, thread pool | 36.7 ms | 37.9 ms | 200.3 ms | 5.29x |
| `overlap_and_lines/line_parallel_workflow/1_workers` | pyahocorasick, thread pool | 36.7 ms | 37.9 ms | 79.7 ms | 2.11x |
| `json/path_lookup/20000_events` | json | 954.9 µs | 1.02 ms | 11.5 ms | 11.3x |
| `json/path_lookup/20000_events` | orjson | 954.9 µs | 1.02 ms | 7.44 ms | 7.32x |
| `json/predicate/20000_events` | json | 3.21 ms | 3.28 ms | 12.6 ms | 3.82x |
| `json/predicate/20000_events` | orjson | 3.21 ms | 3.28 ms | 8.57 ms | 2.61x |
| `json/text_search/20000_events` | json | 1.33 ms | 1.40 ms | 29.0 ms | 20.8x |
| `json/text_search/20000_events` | orjson | 1.33 ms | 1.40 ms | 25.1 ms | 18.0x |
| `json/text_search_every_event/20000_events` | json | 7.13 ms | 7.67 ms | 45.4 ms | 5.92x |
| `json/text_search_every_event/20000_events` | orjson | 7.13 ms | 7.67 ms | 41.4 ms | 5.40x |
| `jsonl/predicate/100000_records` | json | 7.56 ms | 8.14 ms | 60.1 ms | 7.38x |
| `jsonl/predicate/100000_records` | orjson | 7.56 ms | 8.14 ms | 24.5 ms | 3.01x |
| `yaml/predicate/2000_documents` | pyyaml SafeLoader | 8.76 ms | 2.20 ms | 492.2 ms | 224.1x |
| `yaml/predicate/2000_documents` | pyyaml CSafeLoader | 8.76 ms | 2.20 ms | 58.5 ms | 26.6x |
| `yaml/text_search/2000_documents` | pyyaml SafeLoader | 8.82 ms | 2.31 ms | 504.1 ms | 218.4x |
| `yaml/text_search/2000_documents` | pyyaml CSafeLoader | 8.82 ms | 2.31 ms | 63.0 ms | 27.3x |
| `toml/path_lookup/3000_packages` | tomllib | 27.0 µs | 34.8 µs | 35.3 ms | 1016.5x |
| `toml/path_lookup/3000_packages` | rtoml | 27.0 µs | 34.8 µs | 3.18 ms | 91.5x |
| `toml/text_search/3000_packages` | tomllib | 899.1 µs | 920.0 µs | 37.5 ms | 40.7x |
| `toml/text_search/3000_packages` | rtoml | 899.1 µs | 920.0 µs | 5.13 ms | 5.58x |
| `directory/text_search/200_files` | os.walk + re | 4.46 ms | 4.44 ms | 7.24 ms | 1.63x |
| `directory/json_predicate/200_files` | os.walk + json | 10.6 ms | 11.0 ms | 25.2 ms | 2.29x |
| `directory/json_predicate/200_files` | os.walk + orjson | 10.6 ms | 11.0 ms | 16.0 ms | 1.46x |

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

On the machine above with commit `a86256a` and Python 3.13.17: medians of 20 rounds in which the libraries take turns, with every result checked against byteseek's. Compared were `json`, orjson 3.13.0, msgspec 0.23.0, ujson 6.1.0, and pysimdjson 8.0.0 for JSON; PyYAML 6.0.5 with libyaml, ruamel.yaml 0.19.1, ryaml 0.6.1, and msgspec for YAML; and `tomllib`, tomli 2.5.0, rtoml 0.14.0, and msgspec for TOML. msgspec had no types to decode into, which makes it faster. pysimdjson was built from source with `-O3`, as its published wheel is much slower. JSON Lines are read line by line.

## Not Measured

- `agrep_comparison`, as `agrep` was not installed.
- Linux and Windows.

## Running Them

```sh
cargo bench                                                 # everything that needs no download
BYTESEEK_BENCHSUITE_DIR=<directory> cargo bench --bench ripgrep_benchsuite
BYTESEEK_HOLMES_MEMOIRS=<834-0.txt> cargo bench --bench holmes_comparison
python python/benchmarks/parsing_benchmarks.py --data-dir <directory>  # skips files that are missing
```

The files at the top of those two benchmarks say where to get the data.
