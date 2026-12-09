"""Release archives as the CI made them (rezaletlink[-plugins]-<tag>-<target>.{tar.gz,zip}) and
SHA256SUMS.txt. Run in the source folder after the builds."""
import hashlib
import os
import shutil
import sys
import tarfile
import zipfile

V = sys.argv[1]
COMMON = ["LICENSE", "NOTICE", "README.md", "rezaletlink.example.toml"]
BUILDS = [
    ("x86_64-unknown-linux-gnu", "target/x86_64-unknown-linux-gnu/dist/rezaletlink", "rezaletlink", False),
    ("aarch64-unknown-linux-gnu", "target/aarch64-unknown-linux-gnu/dist/rezaletlink", "rezaletlink", False),
    ("x86_64-pc-windows-msvc", "win-rezaletlink.exe", "rezaletlink.exe", False),
    ("x86_64-unknown-linux-gnu", "target-plugins/x86_64-unknown-linux-gnu/dist/rezaletlink", "rezaletlink", True),
    ("aarch64-unknown-linux-gnu", "target-plugins/aarch64-unknown-linux-gnu/dist/rezaletlink", "rezaletlink", True),
    ("x86_64-pc-windows-msvc", "win-plugins-rezaletlink.exe", "rezaletlink.exe", True),
]

shutil.rmtree("pkg", ignore_errors=True)
os.makedirs("pkg")
os.chdir("pkg")
for target, src, exe, plugins in BUILDS:
    name = "rezaletlink-" + ("plugins-" if plugins else "") + V + "-" + target
    os.makedirs(name)
    shutil.copy2("../" + src, name + "/" + exe)
    os.chmod(name + "/" + exe, 0o755)
    for f in COMMON:
        shutil.copy2("../" + f, name + "/" + f)
    shutil.copy2("../THIRD_PARTY_LICENSES" + (".plugins" if plugins else ""), name + "/THIRD_PARTY_LICENSES")
    if plugins:
        os.makedirs(name + "/plugins")
        for p in ("radiosearch", "iarchive"):
            shutil.copy2(f"../plugins/{p}/target/wasm32-wasip2/release/{p}.wasm", f"{name}/plugins/{p}.wasm")
        shutil.copy2("../plugins/README.md", name + "/plugins/README.md")
        shutil.copy2("../crates/rl-plugins/wit/plugin.wit", name + "/plugins/plugin.wit")
    if "windows" in target:
        with zipfile.ZipFile(name + ".zip", "w", zipfile.ZIP_DEFLATED) as z:
            for root, _, files in os.walk(name):
                for f in files:
                    z.write(os.path.join(root, f))
    else:
        with tarfile.open(name + ".tar.gz", "w:gz") as t:
            t.add(name)
    shutil.rmtree(name)
with open("SHA256SUMS.txt", "w") as out:
    for f in sorted(os.listdir(".")):
        if f.endswith((".zip", ".tar.gz")):
            out.write(hashlib.sha256(open(f, "rb").read()).hexdigest() + "  " + f + "\n")
print("ok")
