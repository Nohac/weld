"""A private PipeWire daemon with no hardware or desktop session integration."""

import contextlib
import os
import subprocess
import tempfile
import time
from pathlib import Path


@contextlib.contextmanager
def private_pipewire(log_directory: Path):
    with tempfile.TemporaryDirectory(prefix="weld-pipewire-") as runtime:
        configuration = Path(runtime) / "pipewire.conf"
        configuration.write_text("""
context.properties = {
    core.daemon = true
    core.name = pipewire-0
    support.dbus = false
    mem.warn-mlock = false
}
context.spa-libs = {
    audio.convert.* = audioconvert/libspa-audioconvert
    support.* = support/libspa-support
}
context.modules = [
    { name = libpipewire-module-protocol-native }
    { name = libpipewire-module-spa-node-factory }
    { name = libpipewire-module-client-node }
    { name = libpipewire-module-adapter }
    { name = libpipewire-module-access }
]
""")
        environment = {
            "PIPEWIRE_RUNTIME_DIR": runtime,
            "PIPEWIRE_REMOTE": "pipewire-0",
            "DBUS_SESSION_BUS_ADDRESS": f"unix:path={runtime}/no-dbus",
        }
        with (log_directory / "pipewire.log").open("w") as log:
            daemon = subprocess.Popen(
                ["pipewire", "-c", str(configuration)],
                env=dict(os.environ, **environment),
                stdout=log,
                stderr=subprocess.STDOUT,
            )
            try:
                deadline = time.monotonic() + 5
                while not (Path(runtime) / "pipewire-0").exists():
                    if daemon.poll() is not None or time.monotonic() >= deadline:
                        raise RuntimeError(
                            "private PipeWire failed to start; see pipewire.log"
                        )
                    time.sleep(0.05)
                yield environment
            finally:
                daemon.terminate()
                try:
                    daemon.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    daemon.kill()
                    daemon.wait(timeout=5)
