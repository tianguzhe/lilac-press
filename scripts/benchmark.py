"""Run LilacPress image compression benchmarks and generate a Markdown report."""

from __future__ import annotations

import argparse
from collections import Counter, defaultdict
import json
from pathlib import Path
import platform
import re
import shutil
import statistics
import subprocess
import sys
from tempfile import TemporaryDirectory
import time
import urllib.request

ROOT = Path(__file__).resolve().parent.parent
KODAK_BASE_URL = "https://r0k.us/graphics/kodak/kodak/kodim{:02d}.png"


def run_with_peak_memory(command: list[str], cwd: Path) -> tuple[subprocess.CompletedProcess[str], float | None]:
    """Run a command and return (CompletedProcess, peak_rss_mb)."""
    system = platform.system()
    time_bin = Path("/usr/bin/time")
    wrapped = command
    if time_bin.is_file():
        if system == "Darwin":
            wrapped = [str(time_bin), "-l", *command]
        elif system == "Linux":
            wrapped = [str(time_bin), "-v", *command]

    result = subprocess.run(
        wrapped,
        cwd=cwd,
        text=True,
        capture_output=True,
        check=False,
    )
    peak_mb: float | None = None
    if system == "Darwin":
        match = re.search(r"(\d+)\s+maximum resident set size", result.stderr)
        if match:
            peak_mb = int(match.group(1)) / (1024 * 1024)
    elif system == "Linux":
        match = re.search(r"Maximum resident set size \(kbytes\):\s+(\d+)", result.stderr)
        if match:
            peak_mb = int(match.group(1)) / 1024
    return result, peak_mb


def download_kodak(target_dir: Path, count: int) -> int:
    """Download up to `count` images from the classic Kodak lossless suite."""
    kodak_dir = target_dir / "kodak"
    kodak_dir.mkdir(parents=True, exist_ok=True)
    downloaded = 0
    for idx in range(1, min(count, 24) + 1):
        dest = kodak_dir / f"kodim{idx:02d}.png"
        if dest.is_file() and dest.stat().st_size > 0:
            downloaded += 1
            continue
        url = KODAK_BASE_URL.format(idx)
        try:
            with urllib.request.urlopen(url, timeout=15) as resp:
                dest.write_bytes(resp.read())
            downloaded += 1
        except Exception as exc:  # noqa: BLE001
            print(f"[warn] Failed to download {url}: {exc}", file=sys.stderr)
            break
    return downloaded


def benchmark_cwebp_baseline(corpus_dir: Path, processed_paths: list[str], quality: int) -> dict[str, float] | None:
    """Run Google cwebp as an optional reference baseline when installed."""
    cwebp = shutil.which("cwebp")
    if not cwebp or not processed_paths:
        return None
    orig_total = 0
    out_total = 0
    count = 0
    t0 = time.perf_counter()
    with TemporaryDirectory() as tmp:
        tmp_out = Path(tmp) / "out.webp"
        for rel in processed_paths:
            src = corpus_dir / rel
            if not src.is_file():
                continue
            proc = subprocess.run(
                [cwebp, "-quiet", "-q", str(quality), "-m", "4", str(src), "-o", str(tmp_out)],
                capture_output=True,
                check=False,
            )
            if proc.returncode == 0 and tmp_out.is_file():
                orig_total += src.stat().st_size
                out_total += tmp_out.stat().st_size
                count += 1
    wall_ms = (time.perf_counter() - t0) * 1000.0
    if count == 0 or orig_total == 0:
        return None
    return {
        "count": float(count),
        "orig_kb": orig_total / 1024.0,
        "out_kb": out_total / 1024.0,
        "delta_pct": (out_total - orig_total) / orig_total * 100.0,
        "wall_ms": wall_ms,
    }


def percentile(values: list[float], pct: float) -> float:
    if not values:
        return 0.0
    ordered = sorted(values)
    idx = min(len(ordered) - 1, max(0, round((pct / 100.0) * (len(ordered) - 1))))
    return ordered[idx]


def format_markdown(
    report: dict,
    peak_rss_mb: float | None,
    cwebp_stats: dict[str, dict[str, float]] | None = None,
) -> str:
    lines: list[str] = []
    lines.append("# LilacPress 性能与画质基准报告")
    lines.append("")
    lines.append(f"- **测试集目录**：`{report['corpus_dir']}`")
    if peak_rss_mb is not None:
        lines.append(f"- **压测进程峰值内存 (Peak RSS)**：`{peak_rss_mb:.1f} MB`")
    lines.append("")

    lines.append("## 1. 预设总览")
    lines.append("")
    lines.append(
        "| 预设 | 成功/跳过/失败 | 膨胀数 | 原始总大小 | 输出总大小 | 总压缩率 | 并行墙钟 | 吞吐 (MP/s) | 单图 P50 / P95 | 有损均 PSNR |"
    )
    lines.append("| :--- | :---: | :---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |")

    for preset in report["presets"]:
        items = preset["items"]
        processed = [i for i in items if i["status"] == "processed"]
        skipped = sum(1 for i in items if i["status"] == "skipped")
        failed = sum(1 for i in items if i["status"] == "failed")
        grew = sum(
            1
            for i in processed
            if i["output_bytes"] is not None and i["output_bytes"] >= i["original_bytes"]
        )
        orig_sum = sum(i["original_bytes"] for i in processed)
        out_sum = sum(i["output_bytes"] or 0 for i in processed)
        delta = (out_sum - orig_sum) / orig_sum * 100.0 if orig_sum else 0.0
        times = [i["elapsed_ms"] for i in processed]
        p50 = percentile(times, 50)
        p95 = percentile(times, 95)
        psnrs = [i["psnr_db"] for i in processed if i["psnr_db"] is not None]
        avg_psnr = f"{statistics.mean(psnrs):.2f} dB" if psnrs else "无损"

        lines.append(
            f"| **{preset['label']}** | {len(processed)} / {skipped} / {failed} | {grew} "
            f"| {orig_sum / 1024:.1f} KB | {out_sum / 1024:.1f} KB | **{delta:+.1f}%** "
            f"| {preset['batch_wall_ms']:.1f} ms | {preset['throughput_mp_per_sec']:.2f} "
            f"| {p50:.1f} / {p95:.1f} ms | {avg_psnr} |"
        )
    lines.append("")

    if cwebp_stats:
        lines.append("## 2. Google `cwebp` 基线对照")
        lines.append("")
        lines.append("| 参照配置 | 样本数 | 原始总大小 | 输出总大小 | 总压缩率 | 串行总耗时 |")
        lines.append("| :--- | :---: | ---: | ---: | ---: | ---: |")
        for name, stats in cwebp_stats.items():
            lines.append(
                f"| `{name}` | {int(stats['count'])} | {stats['orig_kb']:.1f} KB "
                f"| {stats['out_kb']:.1f} KB | {stats['delta_pct']:+.1f}% | {stats['wall_ms']:.1f} ms |"
            )
        lines.append("")

    for preset in report["presets"]:
        items = preset["items"]
        processed = [i for i in items if i["status"] == "processed"]
        lines.append(f"## 分类明细 — {preset['label']}")
        lines.append("")
        lines.append("| 分类 | 样本数 | 原始大小 | 输出大小 | 压缩率 | 平均耗时 | 编码模式分布 |")
        lines.append("| :--- | :---: | ---: | ---: | ---: | ---: | :--- |")

        grouped: dict[str, list[dict]] = defaultdict(list)
        for item in processed:
            grouped[item["category"]].append(item)

        for category in sorted(grouped):
            group = grouped[category]
            g_orig = sum(i["original_bytes"] for i in group)
            g_out = sum(i["output_bytes"] or 0 for i in group)
            g_delta = (g_out - g_orig) / g_orig * 100.0 if g_orig else 0.0
            avg_ms = statistics.mean(i["elapsed_ms"] for i in group)
            modes = Counter(i["mode"] for i in group)
            mode_str = ", ".join(f"{k}×{v}" for k, v in modes.most_common())
            lines.append(
                f"| `{category}` | {len(group)} | {g_orig / 1024:.1f} KB | {g_out / 1024:.1f} KB "
                f"| {g_delta:+.1f}% | {avg_ms:.1f} ms | {mode_str} |"
            )
        lines.append("")

        alpha_bad = [i["path"] for i in processed if i["alpha_exact"] is False]
        icc_bad = [i["path"] for i in processed if i["icc_preserved"] is False]
        grew_items = [
            i
            for i in processed
            if i["output_bytes"] is not None and i["output_bytes"] >= i["original_bytes"]
        ]
        slowest = sorted(processed, key=lambda x: x["elapsed_ms"], reverse=True)[:5]

        lines.append(
            f"- **硬约束校验**：Alpha 逐像素精确失败 `{len(alpha_bad)}` 项 · ICC 丢失 `{len(icc_bad)}` 项 · 体积变大 `{len(grew_items)}` 项"
        )
        if grew_items:
            grew_desc = ", ".join(
                f"`{i['path']}` ({(i['output_bytes'] - i['original_bytes']) / i['original_bytes'] * 100:+.1f}%, {i['mode']})"
                for i in grew_items
            )
            lines.append(f"- **体积变大明细**：{grew_desc}")
        if slowest:
            slow_desc = ", ".join(
                f"`{i['path']}` ({i['elapsed_ms']:.1f} ms, {i['mode']})" for i in slowest
            )
            lines.append(f"- **最慢 Top 5**：{slow_desc}")
        lines.append("")

    return "\n".join(lines)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("corpus", nargs="?", type=Path, help="Existing corpus directory to benchmark")
    parser.add_argument(
        "--synthetic",
        type=Path,
        help="Generate synthetic multi-category corpus into this directory and benchmark it",
    )
    parser.add_argument(
        "--with-kodak",
        type=int,
        default=0,
        metavar="N",
        help="Download N images (up to 24) from the Kodak suite into the corpus",
    )
    parser.add_argument("--preset", choices=("balanced", "smaller", "both"), default="both")
    parser.add_argument("--min-kb", type=int, default=0)
    parser.add_argument("--in-place-sim", action="store_true")
    parser.add_argument("--report", type=Path, help="Optional Markdown report output path")
    parser.add_argument("--json", type=Path, help="Optional raw JSON output path")
    args = parser.parse_args()

    # Build release bench binary first so Peak RSS measures runtime, not rustc.
    build_cmd = ["cargo", "build", "--locked", "--release", "--example", "bench"]
    subprocess.run(build_cmd, cwd=ROOT, check=True)
    bench_bin = ROOT / "target" / "release" / "examples" / (
        "bench.exe" if platform.system() == "Windows" else "bench"
    )

    with TemporaryDirectory() as tmp:
        tmp_path = Path(tmp)
        corpus_dir = args.corpus
        if args.synthetic is not None:
            corpus_dir = args.synthetic
            subprocess.run([str(bench_bin), "--generate", str(corpus_dir)], cwd=ROOT, check=True)
        elif corpus_dir is None:
            corpus_dir = tmp_path / "synthetic_corpus"
            subprocess.run([str(bench_bin), "--generate", str(corpus_dir)], cwd=ROOT, check=True)

        if args.with_kodak > 0:
            got = download_kodak(corpus_dir, args.with_kodak)
            print(f"Prepared {got} Kodak reference images.", file=sys.stderr)

        json_path = args.json or (tmp_path / "bench_report.json")
        cmd = [
            str(bench_bin),
            str(corpus_dir),
            "--preset",
            args.preset,
            "--min-kb",
            str(args.min_kb),
            "--json",
            str(json_path),
        ]
        if args.in_place_sim:
            cmd.append("--in-place-sim")

        proc, peak_rss_mb = run_with_peak_memory(cmd, cwd=ROOT)
        if proc.returncode != 0:
            sys.stderr.write(proc.stderr)
            sys.exit(proc.returncode)

        report = json.loads(json_path.read_text(encoding="utf-8"))

        cwebp_stats: dict[str, dict[str, float]] = {}
        if shutil.which("cwebp") and report["presets"]:
            processed_paths = [
                i["path"] for i in report["presets"][0]["items"] if i["status"] == "processed"
            ]
            for q in (75, 60):
                stats = benchmark_cwebp_baseline(corpus_dir, processed_paths, q)
                if stats:
                    cwebp_stats[f"cwebp -q {q} -m 4"] = stats

        markdown = format_markdown(report, peak_rss_mb, cwebp_stats or None)
        print(markdown)
        if args.report:
            args.report.parent.mkdir(parents=True, exist_ok=True)
            args.report.write_text(markdown, encoding="utf-8")
            print(f"Saved report to {args.report}", file=sys.stderr)


if __name__ == "__main__":
    main()
