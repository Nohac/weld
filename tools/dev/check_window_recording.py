"""Exercise hardware recording, CLI/public RPC and MCP in a private nested host."""

import base64
import ctypes
import json
import math
import os
import select
import shlex
import signal
import struct
import subprocess
import tempfile
import time
import wave
from pathlib import Path
from typing import Annotated

import typer

from dev.cli import command
from dev.paths import ROOT


def main(
    no_build: Annotated[bool, typer.Option("--no-build")] = False,
    worker_failure: Annotated[
        bool,
        typer.Option(
            "--worker-failure", help="Kill a private encoder and verify isolation."
        ),
    ] = False,
):
    root = ROOT
    if not no_build:
        subprocess.run(
            [
                "cargo",
                "build",
                "--locked",
                "-j8",
                "-p",
                "weldwm",
                "-p",
                "weld-control",
                "--bins",
            ],
            cwd=root,
            check=True,
        )
    (root / "target/validation").mkdir(parents=True, exist_ok=True)
    run = Path(tempfile.mkdtemp(prefix="recording-", dir=root / "target/validation"))
    tone = run / "tone.wav"
    with wave.open(str(tone), "wb") as audio:
        audio.setparams((2, 2, 48000, 0, "NONE", "not compressed"))
        audio.writeframes(
            b"".join(
                struct.pack(
                    "<hh", *([int(math.sin(i * 440 * math.tau / 48000) * 1000)] * 2)
                )
                for i in range(48000)
            )
        )
    config = run / "host.config"
    config.write_text("font monospace 14\ndefault_border pixel 2\n")
    display = run / "wayland"
    socket = run / "weld-control/wayland.sock"
    ctl = [str(root / "target/debug/weldctl"), "--socket", str(socket)]
    print(f"Logs: {run}", flush=True)

    def rpc(method, **params):
        result = subprocess.run(
            [*ctl, "rpc"],
            input=json.dumps(
                {"jsonrpc": "2.0", "id": 1, "method": method, "params": params}
            ),
            text=True,
            capture_output=True,
            check=True,
            timeout=40,
        )
        response = json.loads(result.stdout)
        if "error" in response:
            raise RuntimeError(response["error"])
        return response["result"]

    def wait(predicate, description):
        end = time.monotonic() + 30
        while time.monotonic() < end:
            if host.poll() is not None:
                raise RuntimeError(f"host exited: {run / 'host.log'}")
            value = predicate()
            if value:
                return value
            time.sleep(0.05)
        raise RuntimeError(f"timed out waiting for {description}")

    with (run / "host.log").open("w") as log:
        host = subprocess.Popen(
            [
                str(root / "target/debug/weldwm"),
                "--backend",
                "nested",
                "--config",
                str(config),
                "--wayland-socket",
                str(display),
                "--scale",
                "1",
            ],
            cwd=root,
            stdout=log,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )
        try:
            wait(socket.exists, "private control socket")
            subprocess.run(
                [
                    *ctl,
                    "launch",
                    "--headless",
                    "--control",
                    "--owner",
                    "recording-probe",
                    "--",
                    "foot",
                    "--app-id=weld-recording-probe",
                    "sh",
                    "-c",
                    f"while true; do paplay {shlex.quote(str(tone))}; done & "
                    "i=0; while true; do printf '\\033[H\\033[2JFrame %s\\n' \"$i\"; i=$((i+1)); sleep 0.016; done",
                ],
                check=True,
                capture_output=True,
                timeout=10,
            )

            def window():
                return next(
                    (
                        item
                        for item in rpc("find", owner="recording-probe")["windows"]
                        if item.get("control")
                    ),
                    None,
                )

            target = wait(window, "controlled Foot")
            control = target["control"]
            wait(lambda: window().get("application_viewport"), "initial frame")
            options = {
                "duration_ms": 700,
                "include_audio": True,
                "region": {"x": 0, "y": 0, "width": 160, "height": 96},
            }
            result = subprocess.check_output(
                [
                    *ctl,
                    "window",
                    "record",
                    "--control",
                    control,
                    "--options",
                    json.dumps(options),
                    "--json",
                ],
                text=True,
                timeout=30,
            )
            info = json.loads(result)
            assert info["status"] == "complete", info
            assert info["frames"] == [], "recording replies default to summary metadata"
            info = rpc("recording_info", recording=info["id"], include_frames=True)
            assert len(info["frames"]) >= 3, info
            assert info["include_audio"] and info["audio_packet_count"] > 0, info
            (run / "recording.json").write_text(json.dumps(info, indent=2))
            recording = info["id"]
            sheet_options = {"frames": 6, "width": 600, "height": 240}
            sheet = rpc(
                "recording_sheet",
                recording=recording,
                options=sheet_options,
                output=str(run / "sheet.png"),
            )
            assert len(sheet["tiles"]) == 6
            assert struct.unpack(
                ">II", base64.b64decode(sheet["png_base64"])[16:24]
            ) == (600, 240)
            frame = rpc(
                "recording_frame",
                recording=recording,
                options={"at_ms": 350},
                output=str(run / "frame.png"),
            )
            assert frame["tiles"][0]["frame"]["time_us"] <= 350000
            rpc("recording_export", recording=recording, output=str(run / "clip.mkv"))
            probe = json.loads(
                subprocess.check_output(
                    [
                        "ffprobe",
                        "-v",
                        "error",
                        "-count_frames",
                        "-show_streams",
                        "-show_format",
                        "-of",
                        "json",
                        str(run / "clip.mkv"),
                    ],
                    text=True,
                )
            )
            assert int(probe["streams"][0]["nb_read_frames"]) == len(info["frames"]), (
                probe
            )
            assert any(
                stream["codec_type"] == "audio" for stream in probe["streams"]
            ), probe
            pcm = subprocess.check_output(
                [
                    "ffmpeg",
                    "-v",
                    "error",
                    "-i",
                    str(run / "clip.mkv"),
                    "-map",
                    "0:a:0",
                    "-f",
                    "s16le",
                    "-",
                ],
                timeout=15,
            )
            assert any(pcm), "recording audio was silent"
            pixels = subprocess.check_output(
                [
                    "ffmpeg",
                    "-v",
                    "error",
                    "-i",
                    str(run / "clip.mkv"),
                    "-frames:v",
                    "1",
                    "-f",
                    "image2pipe",
                    "-c:v",
                    "png",
                    "-",
                ],
                timeout=15,
            )
            assert struct.unpack(">II", pixels[16:24]) == (
                info["width"],
                info["height"],
            ), "exported video exposed encoder padding"
            print(
                f"PASS native AV1 recording: {len(info['frames'])} frames, {info['dropped_frames']} coalesced/dropped; PNG inspection and video export",
                flush=True,
            )
            rpc("recording_release", recording=recording)
            try:
                rpc("recording_info", recording=recording)
            except RuntimeError:
                pass
            else:
                raise AssertionError("released recording still readable")

            if worker_failure:

                def workers():
                    children = set()
                    for task in Path(f"/proc/{host.pid}/task").glob("*/children"):
                        try:
                            pids = task.read_text().split()
                        except FileNotFoundError:
                            continue
                        for pid in pids:
                            process = Path("/proc") / pid
                            try:
                                args = (process / "cmdline").read_bytes().split(b"\0")
                                if args[1:] == [b"--internal-media-worker", b""] and (
                                    process / "exe"
                                ).samefile(f"/proc/{host.pid}/exe"):
                                    children.add(int(pid))
                            except (FileNotFoundError, ProcessLookupError):
                                continue
                    return children

                wait(lambda: not workers(), "completed inspection workers to exit")
                doomed = rpc(
                    "record", control=control, options={"duration_ms": 8000}, wait=False
                )
                wait(
                    lambda: (
                        rpc("recording_info", recording=doomed["id"])["frame_count"] > 0
                    ),
                    "first worker frame",
                )
                (pid,) = workers()
                # The project's Python build can omit the Linux pidfd wrappers.
                libc = ctypes.CDLL(None, use_errno=True)
                worker = libc.pidfd_open(pid, 0)
                if worker < 0:
                    raise OSError(ctypes.get_errno(), "pidfd_open")
                try:
                    survivor = rpc(
                        "record",
                        control=control,
                        options={"duration_ms": 1800},
                        wait=False,
                    )
                    wait(
                        lambda: (
                            rpc("recording_info", recording=survivor["id"])[
                                "frame_count"
                            ]
                            > 0
                        ),
                        "second worker frame",
                    )
                    active = workers()
                    if pid not in active or len(active) != 2:
                        raise RuntimeError("private encoder children changed")
                    if libc.pidfd_send_signal(worker, signal.SIGKILL, None, 0) != 0:
                        raise OSError(ctypes.get_errno(), "pidfd_send_signal")
                finally:
                    os.close(worker)
                wait(
                    lambda: (
                        rpc("recording_info", recording=doomed["id"])["status"]
                        == "failed"
                    ),
                    "failed recording after worker exit",
                )
                rpc("input", control=control, actions=[["p", "a"]])
                wait(
                    lambda: (
                        rpc("recording_info", recording=survivor["id"])["status"]
                        == "complete"
                    ),
                    "independent recording to complete",
                )
                for clip in (doomed, survivor):
                    rpc("recording_release", recording=clip["id"])
                wait(lambda: not workers(), "worker reaping")
                print(
                    "PASS encoder crash contained, input and concurrent recording survived",
                    flush=True,
                )

            timeline = {
                "actions": [
                    ["at", 100],
                    ["p", 57, 30, 0],
                    ["m", 5, 5],
                    ["b", 272, True],
                    ["m", 100, 60, 100],
                    ["b", 272, False],
                    ["at", 500],
                    ["p", 57, 20, 0],
                ]
            }
            combined = json.loads(
                subprocess.check_output(
                    [
                        *ctl,
                        "window",
                        "record-input",
                        "--control",
                        control,
                        "--options",
                        json.dumps(
                            {**options, "duration_ms": 900, "include_cursor": True}
                        ),
                        "--input",
                        json.dumps(timeline),
                        "--json",
                    ],
                    text=True,
                    timeout=30,
                )
            )
            assert combined["recording"]["status"] == "complete", combined
            assert combined["input"]["complete"], combined
            assert combined["input"]["completed_actions"] == 8, combined
            times = combined["input"]["action_times_ms"]
            assert times[0] >= 100 and times[6] >= 500 and times[-1] < 900, combined
            assert times[4] - times[3] >= 100, combined
            (run / "record-input.json").write_text(json.dumps(combined, indent=2))
            recorded = rpc(
                "recording_info",
                recording=combined["recording"]["id"],
                include_events=True,
            )
            assert (
                recorded["include_cursor"] is True and recorded["event_count"] == 6
            ), recorded
            assert [event["index"] for event in recorded["events"]] == [
                1,
                2,
                3,
                4,
                5,
                7,
            ], recorded
            assert all(
                event["complete"] and event["time_us"] // 1000 == times[event["index"]]
                for event in recorded["events"]
            ), recorded
            event_sheet = rpc(
                "recording_sheet",
                recording=recorded["id"],
                options={
                    "events": {"indices": [2, 4], "offset_ms": 40},
                    "labels": True,
                    "captions": ["Pointer positioned", "Drag completed"],
                    "width": 640,
                    "height": 240,
                },
                output=str(run / "event-sheet.png"),
            )
            assert (
                len(event_sheet["tiles"]) == 2
                and event_sheet["tiles"][1]["event"]["index"] == 4
            ), event_sheet
            assert all(
                tile["gutter"]["y"] >= tile["y"] + tile["height"]
                for tile in event_sheet["tiles"]
            ), event_sheet
            rpc("recording_release", recording=combined["recording"]["id"])
            print(
                "PASS single-call recording, absolute offsets, grouped keyboard input and smooth pointer drag",
                flush=True,
            )

            rpc("input", control=control, actions=[["m", 120, 80]])

            def cursor_patch(snapshot):
                sx, sy = snapshot["pixel_scale"]["x"], snapshot["pixel_scale"]["y"]
                crop = (
                    f"crop={int(45 * sx)}:{int(45 * sy)}:{int(105 * sx)}:{int(65 * sy)}"
                )
                return subprocess.check_output(
                    [
                        "ffmpeg",
                        "-v",
                        "error",
                        "-i",
                        "pipe:0",
                        "-vf",
                        crop,
                        "-f",
                        "rawvideo",
                        "-pix_fmt",
                        "rgba",
                        "pipe:1",
                    ],
                    input=base64.b64decode(snapshot["png_base64"]),
                    timeout=10,
                )

            plain = rpc("capture", control=control)
            plain_patch = cursor_patch(plain)
            visible = wait(
                lambda: (
                    image
                    if cursor_patch(
                        image := rpc("capture", control=control, include_cursor=True)
                    )
                    != plain_patch
                    else None
                ),
                "visible controller cursor",
            )
            assert (
                cursor_patch(rpc("capture", control=control, include_cursor=False))
                == plain_patch
            )
            (run / "cursor-off.png").write_bytes(base64.b64decode(plain["png_base64"]))
            (run / "cursor-on.png").write_bytes(base64.b64decode(visible["png_base64"]))
            toggled = rpc(
                "record", control=control, options={"duration_ms": 1000}, wait=False
            )
            assert toggled["include_cursor"] is False
            assert (
                rpc("recording_cursor", recording=toggled["id"], include_cursor=True)[
                    "include_cursor"
                ]
                is True
            )
            rpc("input", control=control, actions=[["m", 30, 30]])
            assert (
                rpc("recording_cursor", recording=toggled["id"], include_cursor=False)[
                    "include_cursor"
                ]
                is False
            )
            wait(
                lambda: (
                    rpc("recording_info", recording=toggled["id"])["status"]
                    == "complete"
                ),
                "cursor-toggle recording completion",
            )
            rpc("recording_release", recording=toggled["id"])
            print(
                "PASS cursor opt-in/toggling, acknowledged input timeline and annotated event sheets",
                flush=True,
            )

            pending = rpc(
                "record", control=control, options={"duration_ms": 5000}, wait=False
            )
            rpc("input", control=control, actions=[["p", "a"]])
            rpc(
                "permissions",
                id=target["id"],
                view=False,
                keyboard=True,
                pointer=True,
                resize=True,
            )
            wait(lambda: window().get("control") != control, "revoked recording grant")
            try:
                rpc("recording_info", recording=pending["id"])
            except RuntimeError:
                pass
            else:
                raise AssertionError("recording outlived its View grant")
            rpc(
                "permissions",
                id=target["id"],
                view=True,
                keyboard=True,
                pointer=True,
                resize=True,
            )
            target = wait(
                lambda: (
                    candidate
                    if (candidate := window())["capabilities"]["view"]
                    else None
                ),
                "new View grant",
            )
            control = target["control"]
            wait(
                lambda: window().get("application_viewport"),
                "replacement controlled frame",
            )
            with subprocess.Popen(
                [*ctl, "mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=log
            ) as mcp:
                mcp_stdin = mcp.stdin
                mcp_stdout = mcp.stdout
                if mcp_stdin is None or mcp_stdout is None:
                    raise RuntimeError("MCP process pipes were not created")

                def request(identifier, method, params):
                    mcp_stdin.write(
                        json.dumps(
                            {
                                "jsonrpc": "2.0",
                                "id": identifier,
                                "method": method,
                                "params": params,
                            }
                        ).encode()
                        + b"\n"
                    )
                    mcp_stdin.flush()
                    if not select.select([mcp_stdout], [], [], 30)[0]:
                        raise RuntimeError(f"MCP timed out: {identifier}")
                    response = json.loads(mcp_stdout.readline())
                    assert (
                        response.get("id") == identifier and "error" not in response
                    ), response
                    result = response["result"]
                    assert not result.get("isError"), result
                    return result

                request(
                    1,
                    "initialize",
                    {
                        "protocolVersion": "2025-11-25",
                        "capabilities": {},
                        "clientInfo": {"name": "recording-probe", "version": "1"},
                    },
                )
                mcp_stdin.write(
                    b'{"jsonrpc":"2.0","method":"notifications/initialized"}\n'
                )
                mcp_stdin.flush()
                tools = request(2, "tools/list", {})["tools"]
                schema = next(
                    tool for tool in tools if tool["name"] == "window_record"
                )["inputSchema"]
                assert "duration_ms" in schema["properties"]["options"]["properties"]
                schema = next(
                    tool for tool in tools if tool["name"] == "window_record_input"
                )["inputSchema"]
                assert "actions" in schema["properties"]["input"]["properties"]
                combined = request(
                    3,
                    "tools/call",
                    {
                        "name": "window_record_input",
                        "arguments": {
                            "control": control,
                            "options": {**options, "codec": "h264"},
                            "input": {"actions": [["at", 100], ["p", "a", 30, 0]]},
                        },
                    },
                )["structuredContent"]
                assert combined["input"]["complete"], combined
                assert combined["input"]["action_times_ms"][0] >= 100, combined
                info = combined["recording"]
                assert info["status"] == "complete", info
                image = request(
                    4,
                    "tools/call",
                    {
                        "name": "window_recording_sheet",
                        "arguments": {
                            "recording": info["id"],
                            "options": sheet_options,
                        },
                    },
                )
                assert any(
                    item["type"] == "image" and item["mimeType"] == "image/png"
                    for item in image["content"]
                )
                assert "png_base64" not in image["structuredContent"]
                request(
                    5,
                    "tools/call",
                    {
                        "name": "window_recording_release",
                        "arguments": {"recording": info["id"]},
                    },
                )
                mcp_stdin.close()
                mcp.wait(timeout=5)
            print(
                "PASS typed key sequence during recording, grant revocation, MCP H.264 recording and direct image delivery",
                flush=True,
            )
        finally:
            os.killpg(host.pid, signal.SIGTERM)
            try:
                host.wait(timeout=20)
            except subprocess.TimeoutExpired:
                os.killpg(host.pid, signal.SIGKILL)
                host.wait(timeout=5)
        assert host.returncode == 0, host.returncode
    print("PASS isolated host shutdown", flush=True)


app = command(main, help=__doc__)


if __name__ == "__main__":
    app()
