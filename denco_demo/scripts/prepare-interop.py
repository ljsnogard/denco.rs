#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""denco demo × interop-lab 五语言文件矩阵（可选，`run-all.sh --matrix interop-lab`）。

两个方向：

1. **denco → 五语言（中立校验）**：
   - 把 interop-lab 的 `results/<lang>.{json,msgpack}`（cpp/go/csharp/java/ts）拷贝到
     `<run-dir>/results/`；
   - 调 `demo_interop --emit-canonical <run-dir>/results` 写出 `denco.json`（JSON
     `OptionRepr::Null`）与 `denco.msgpack`（MP `MapName`+`Null`）；
   - 把 interop-lab 的 `fixtures/` 符号链接到 `<run-dir>/fixtures`，并把
     `verify.py` 的 `languages` 列表**追加 `denco`** 后拷到 `<run-dir>/verify.py`，
     运行中立校验（python3-msgpack），要求 6 种语言全部 PASS。

2. **五语言 → denco**：
   - 调 `demo_interop --read-results <interop-lab>/results` 逐个解码五语言写出的
     JSON/MP 结果并与 canonical 语义比较；
   - 已知不兼容项（Go 的 msgpack 用 int64 tag `0xd3`，denco u64 解码只接受无符号
     tag，见 MATRIX §4 #6）由 demo 侧打印 `SKIP` 并计入 skip，不隐藏。

退出码：0 = 两个方向都通过（允许上述有据可查的 SKIP）；1 = 失败；
3 = interop-lab 目录/结果文件缺失（调用方应打印 `SKIP matrix=interop-lab`）。

用法 / usage:
  scripts/prepare-interop.py --run-dir <dir> --demo-bin <demo_interop> \\
      --interop-lab <interop-lab-dir>
"""

from __future__ import annotations

import argparse
import re
import shutil
import subprocess
import sys
from pathlib import Path

LANGS = ["cpp", "go", "csharp", "java", "ts"]


def log(line: str) -> None:
    print(line, flush=True)


def fail(message: str) -> int:
    print(f"FAIL interop-matrix: {message}", file=sys.stderr, flush=True)
    return 1


def run(cmd: list[str], what: str) -> subprocess.CompletedProcess[str]:
    result = subprocess.run(cmd, capture_output=True, text=True)
    if result.stdout:
        sys.stdout.write(result.stdout)
    if result.stderr:
        sys.stderr.write(result.stderr)
    if result.returncode != 0:
        fail(f"{what} 退出码 {result.returncode}（命令：{' '.join(cmd)}）")
    return result


def patch_verify(interop_lab: Path, run_dir: Path) -> Path:
    """把 interop-lab 的 verify.py 的 languages 列表追加 `denco` 后写入 run_dir。"""
    source = (interop_lab / "verify.py").read_text("utf-8")
    # verify.py 里有两处 `languages = [...]`（enum 分支与 main 分支），全部追加
    # `denco`，避免只改到 enum 分支而漏掉主校验路径。
    patched, count = re.subn(
        r"languages\s*=\s*\[[^\]]*\]",
        'languages = ["cpp", "go", "csharp", "java", "ts", "denco"]',
        source,
    )
    if count == 0:
        raise SystemExit("无法在 verify.py 中定位 languages 列表")
    target = run_dir / "verify.py"
    target.write_text(patched, "utf-8")
    return target


def main() -> int:
    parser = argparse.ArgumentParser(description="denco demo × interop-lab 文件矩阵")
    parser.add_argument("--run-dir", required=True, help="证据输出目录")
    parser.add_argument("--demo-bin", required=True, help="demo_interop 可执行文件")
    parser.add_argument("--interop-lab", required=True, help=".tmp/interop-lab 目录")
    args = parser.parse_args()

    run_dir = Path(args.run_dir)
    interop_lab = Path(args.interop_lab)
    if not interop_lab.is_dir():
        log(f"SKIP matrix=interop-lab（目录不存在：{interop_lab}；可选矩阵未跑）")
        return 3
    source_results = interop_lab / "results"
    missing = [
        name
        for lang in LANGS
        for name in (f"{lang}.json", f"{lang}.msgpack")
        if not (source_results / name).is_file()
    ]
    if missing:
        log(
            "SKIP matrix=interop-lab（缺少结果文件："
            + ", ".join(missing)
            + "；可选矩阵未跑）"
        )
        return 3
    if not (interop_lab / "fixtures" / "canonical.json").is_file():
        log(f"SKIP matrix=interop-lab（缺少 fixtures：{interop_lab / 'fixtures'}）")
        return 3
    if not (interop_lab / "verify.py").is_file():
        log(f"SKIP matrix=interop-lab（缺少 verify.py：{interop_lab / 'verify.py'}）")
        return 3
    demo_bin = Path(args.demo_bin)
    if not demo_bin.is_file():
        return fail(f"demo_interop 不存在：{demo_bin}")

    run_dir.mkdir(parents=True, exist_ok=True)

    # 1) 准备 results 拷贝 + fixtures 符号链接。
    results = run_dir / "results"
    if results.exists():
        shutil.rmtree(results)
    results.mkdir()
    for lang in LANGS:
        for suffix in ("json", "msgpack"):
            shutil.copy2(source_results / f"{lang}.{suffix}", results)
    fixtures = run_dir / "fixtures"
    if fixtures.is_symlink() or fixtures.exists():
        fixtures.unlink()
    fixtures.symlink_to((interop_lab / "fixtures").resolve(), target_is_directory=True)

    # 2) denco → 五语言：写 denco.json / denco.msgpack。
    emit = run([str(demo_bin), "--emit-canonical", str(results)], "demo_interop --emit-canonical")
    if emit.returncode != 0:
        return 1

    # 3) 中立校验（verify.py 追加 denco 后要求 6 种语言 PASS）。
    verify = patch_verify(interop_lab, run_dir)
    verified = run([sys.executable, str(verify), str(results)], "verify.py（6 语言）")
    if verified.returncode != 0:
        return 1
    if "PASS verify all 6 languages" not in verified.stdout:
        return fail("verify.py 未输出 `PASS verify all 6 languages`")

    # 4) 五语言 → denco：解码五语言结果并比对。
    read = run(
        [str(demo_bin), "--read-results", str(source_results)],
        "demo_interop --read-results",
    )
    if read.returncode != 0:
        return 1
    if "OK interop read-results" not in read.stdout:
        return fail("demo_interop --read-results 未输出 OK")
    match = re.search(r"pass=(\d+) skip=(\d+)", read.stdout)
    pass_count = int(match.group(1)) if match else 0
    skip_count = int(match.group(2)) if match else 0
    if pass_count + skip_count != len(LANGS) * 2:
        return fail(
            f"read-results 结果数不符：pass={pass_count} skip={skip_count}"
        )

    log(
        "OK interop matrix verify=6/6 read-results="
        f"{pass_count}/{len(LANGS) * 2} skip={skip_count}"
    )
    log(f"证据 / evidence: {run_dir}")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except AssertionError as error:
        print(f"FAIL interop-matrix: {error}", file=sys.stderr)
        raise SystemExit(1)
