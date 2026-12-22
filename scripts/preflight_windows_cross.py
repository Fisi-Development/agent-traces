"""Check prerequisites before cross-building agent-traces with cargo xwin."""

from pathlib import Path
import shutil
import subprocess
import sys
import tomllib


CHECKOUT = Path(__file__).resolve().parents[1]
TARGET = "x86_64-pc-windows-msvc"


def main() -> int:
    with (CHECKOUT / "rust-toolchain.toml").open("rb") as toolchain_file:
        channel = tomllib.load(toolchain_file)["toolchain"]["channel"]

    install_target = f"rustup target add {TARGET} --toolchain {channel}"
    try:
        installed = subprocess.run(
            ["rustup", "target", "list", "--installed", "--toolchain", channel],
            cwd=CHECKOUT,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            check=True,
        )
    except FileNotFoundError:
        print("rustup is missing from PATH. Install Rust with rustup.", file=sys.stderr)
        return 1
    except subprocess.CalledProcessError as error:
        print(f"Could not list installed targets for Rust {channel}.", file=sys.stderr)
        if error.stderr:
            print(error.stderr.rstrip(), file=sys.stderr)
        print(f"Install the pinned toolchain with `rustup toolchain install {channel}`.", file=sys.stderr)
        print(f"Then run `{install_target}`.", file=sys.stderr)
        return 1

    ready = True
    if TARGET not in installed.stdout.splitlines():
        print(f"{TARGET} is missing from Rust {channel}. Run `{install_target}`.", file=sys.stderr)
        ready = False
    if shutil.which("llvm-lib") is None:
        print("llvm-lib is missing from PATH. On macOS, run `brew install llvm lld`.", file=sys.stderr)
        print('Then run `export PATH="$(brew --prefix llvm)/bin:$(brew --prefix lld)/bin:$PATH"`.', file=sys.stderr)
        ready = False

    return 0 if ready else 1


if __name__ == "__main__":
    sys.exit(main())
