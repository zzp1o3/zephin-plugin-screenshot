"""把编译好的截图插件 exe 与 package/ 目录打包为内置插件 zip。"""
import json
import pathlib
import sys
import zipfile

root = pathlib.Path(__file__).resolve().parent
repo = root.parent.parent
exe = repo / "target" / "release" / "zephin-plugin-screenshot.exe"
pkg = root / "package"
version = json.loads((pkg / "zephin-plugin.json").read_text(encoding="utf-8"))["version"]
out = repo / "assets" / "plugins" / f"screenshot-{version}.zip"
if not exe.is_file():
    sys.exit(f"缺少插件可执行文件：{exe}（先运行 cargo build --release -p zephin-plugin-screenshot）")
out.parent.mkdir(parents=True, exist_ok=True)
with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED, compresslevel=9) as z:
    for path in sorted(pkg.rglob("*")):
        if path.is_file():
            z.write(path, path.relative_to(pkg).as_posix())
    z.write(exe, "plugin.exe")
print(out, out.stat().st_size)
