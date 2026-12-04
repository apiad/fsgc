"""Anonymous live integration test using isolated, disposable consumer caches."""
import fcntl
import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time

MODEL = "hf-internal-testing/tiny-random-bert"
REVISION = "f171d7baecaf37b5da5a3616d8833b9969753535"
ETAG = "0473a084265e924a69db9c05daaea027c7129156"


def age(path):
    old = time.time() - 90 * 86400
    os.utime(path, (old, old))


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def run(root, *opts, expected=(), evicted=0):
    output = subprocess.check_output(
        [sys.argv[1], root, "--auto", "--min-free-bytes", "18446744073709551615", *opts],
        text=True,
    )
    print(output, end="", flush=True)
    for reason in expected:
        assert reason in output, reason
    assert f" evicted={evicted} " in output
    return output


def main(work):
    os.environ.update(
        HF_HOME=str(work / "hf-home"),
        HF_HUB_DISABLE_SYMLINKS="1",
        HF_HUB_DISABLE_XET="1",
        HF_HUB_DISABLE_IMPLICIT_TOKEN="1",
        HF_ENDPOINT="https://huggingface.co",
    )
    os.environ.pop("HF_HUB_OFFLINE", None)
    for name in tuple(os.environ):
        if name.lower().endswith("_proxy") or name in {"HF_TOKEN", "HUGGING_FACE_HUB_TOKEN"}:
            del os.environ[name]
    from huggingface_hub import hf_hub_download

    hub = work / "hub"

    def download(model=MODEL, revision=REVISION, local_only=False):
        return Path(hf_hub_download(
            model, "model.safetensors", revision=revision, cache_dir=hub,
            token=False, local_files_only=local_only,
        ))

    weight = download()
    assert not weight.is_symlink()
    model_sha = digest(weight)
    print(f"model={MODEL}@{REVISION} bytes={weight.stat().st_size} sha256={model_sha}", flush=True)
    assert weight.stat().st_size == 520212
    assert model_sha == "965f02b6a7e5520fc12f710e4e3b6132f697f1c8f648819553c5ade86752d2de"
    age(weight)
    repo = weight.parents[2]
    mutable = repo / "snapshots/main/model.safetensors"
    mutable.parent.mkdir()
    shutil.copy2(weight, mutable)
    age(mutable)
    alternate = repo / "snapshots" / ("b" * 40) / weight.name
    alternate.parent.mkdir()
    shared = repo / "blobs" / ETAG
    shutil.copy2(weight, shared)
    age(weight)
    alternate.symlink_to(Path("../../blobs") / ETAG)
    run(hub, expected=("shared Hub blob",))
    assert alternate.is_symlink() and digest(alternate) == model_sha
    shared.unlink()
    alternate.unlink()
    hardlink = work / "hardlink"
    os.link(weight, hardlink)
    age(weight)
    run(hub, expected=("unsupported ownership, links",))
    hardlink.unlink()
    pin = weight.parent / ".fsgc-pin"
    pin.touch()
    run(hub, expected=("ancestor or cache pin",))
    pin.unlink()
    run(hub, "--remote-probes", "0", expected=("budget exhausted or disabled",))
    run(hub, "--remote-bytes", "1", expected=("budget exhausted or disabled",))
    lock = hub / ".locks" / repo.name / f"{ETAG}.lock"
    with lock.open("a") as held_lock:
        fcntl.flock(held_lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        run(hub, expected=("Hub download lock active",))
    with weight.open("rb"):
        run(hub, expected=("active or lease unavailable",))
    with weight.open("r+b") as stream:
        first = stream.read(1)
        stream.seek(0)
        stream.write(bytes([first[0] ^ 1]))
    age(weight)
    run(hub, expected=("local file differs",))
    with weight.open("r+b") as stream:
        stream.write(first)
    age(weight)
    run(hub, expected=(f"sha256={model_sha}",), evicted=1)
    assert not weight.exists() and mutable.is_file()
    assert digest(download()) == model_sha
    assert download(local_only=True) == weight
    run(hub, expected=("recent access or modification",))
    private_root = work / "inaccessible"
    inaccessible = private_root / "models--hf-internal-testing--fsgc-no-such-repo" / "snapshots" / REVISION / weight.name
    inaccessible.parent.mkdir(parents=True)
    shutil.copy2(weight, inaccessible)
    age(inaccessible)
    run(private_root, expected=("anonymous public origin unavailable",))
    assert inaccessible.is_file()

    if os.environ.get("FSGC_PUBLIC_MEDIUM") == "1":
        model = "sentence-transformers/paraphrase-MiniLM-L3-v2"
        commit = "4ca70771034acceecb2e72475f72050fcdde4ddc"
        options = dict(revision=commit, cache_dir=hub, token=False)
        name = "onnx/model_qint8_arm64.onnx"
        medium = Path(hf_hub_download(model, name, **options))
        assert not medium.is_symlink() and medium.stat().st_size == 17480501
        sha = digest(medium)
        assert sha == "44a2d6852c28e7a4cff4d77a8bc8d5ca2a8b38884c1fa746e6652d830109e0c2"
        print(f"model={model}@{commit} bytes={medium.stat().st_size} sha256={sha}", flush=True)
        age(medium)
        run(hub, expected=("budget exhausted or disabled",))
        run(hub, "--remote-bytes", "20000000", expected=(f"sha256={sha}",), evicted=1)
        assert not medium.exists()
        assert digest(Path(hf_hub_download(model, name, **options))) == sha
        assert Path(hf_hub_download(model, name, local_files_only=True, **options)) == medium

    cargo_home = work / "cargo"
    project = work / "project"
    (project / "src").mkdir(parents=True)
    (project / "src/main.rs").write_text("cfg_if::cfg_if! { if #[cfg(unix)] { fn main() {} } }\n")
    (project / "Cargo.toml").write_text(
        '[package]\nname = "public-fixture"\nversion = "0.1.0"\nedition = "2021"\n'
        '[dependencies]\ncfg-if = "=1.0.0"\n'
    )
    env = dict(os.environ, CARGO_HOME=str(cargo_home), CARGO_TARGET_DIR=str(work / "target"))

    def cargo(*args):
        subprocess.run(["cargo", *args], cwd=project, env=env, check=True, timeout=90)

    cargo("fetch")
    archive, = cargo_home.glob("registry/cache/*/cfg-if-1.0.0.crate")
    crate_sha = digest(archive)
    assert crate_sha == "baf1de4339761588bc0619e3cbc0120ee582ebb74b53b4efbf79117bd2da40fd"
    print(f"crate=cfg-if@1.0.0 bytes={archive.stat().st_size} sha256={crate_sha}", flush=True)
    age(archive)
    run(cargo_home, "--dry-run", expected=(f"sha256={crate_sha}", "would-evict tier=Public"))
    contents = archive.read_bytes()
    archive.write_bytes(bytes([contents[0] ^ 1]) + contents[1:])
    age(archive)
    run(cargo_home, expected=("local file differs",))
    archive.write_bytes(contents)
    age(archive)
    run(cargo_home, expected=(f"sha256={crate_sha}",), evicted=1)
    assert not archive.exists()
    cargo("fetch", "--locked")
    assert digest(archive) == crate_sha
    cargo("run", "--offline", "--locked")
    print("Both consumers rediscovered and used their restored cache entries.", flush=True)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="fsgc-public-", dir=os.environ.get("TMPDIR")) as temp:
        main(Path(temp))
