"""Verify the pinned Windows CLI's native signed-out Desktop startup contract.

Publish receipt.json only. The other directories contain disposable profiles.
"""

import argparse
from contextlib import contextmanager
import ctypes
from ctypes import wintypes
from datetime import datetime, timezone
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import queue
import re
import stat
import subprocess
import sys
from threading import Thread
import time


CASE_TIMEOUT = 30
CLEANUP_TIMEOUT = 5
MAX_LINE = 1024 * 1024
BOOTSTRAP = ("-c", "features.code_mode_host=true", "app-server", "--analytics-default-enabled")
SYSTEM_ENV = {
    "COMSPEC", "NUMBER_OF_PROCESSORS", "OS", "PATHEXT", "PROCESSOR_ARCHITECTURE",
    "PROCESSOR_IDENTIFIER", "SYSTEMDRIVE", "SYSTEMROOT", "WINDIR",
}


class GateFailure(Exception):
    """Safe fixed text suitable for the redacted receipt."""


def require(condition, failure):
    if not condition:
        raise GateFailure(failure)


class BasicJobLimits(ctypes.Structure):
    _fields_ = [
        ("process_user_time", ctypes.c_int64), ("job_user_time", ctypes.c_int64),
        ("flags", wintypes.DWORD), ("min_working_set", ctypes.c_size_t),
        ("max_working_set", ctypes.c_size_t), ("active_process_limit", wintypes.DWORD),
        ("affinity", ctypes.c_size_t), ("priority_class", wintypes.DWORD),
        ("scheduling_class", wintypes.DWORD),
    ]


class ExtendedJobLimits(ctypes.Structure):
    _fields_ = [
        ("basic", BasicJobLimits), ("io_counters", ctypes.c_uint64 * 6),
        ("process_memory_limit", ctypes.c_size_t), ("job_memory_limit", ctypes.c_size_t),
        ("peak_process_memory", ctypes.c_size_t), ("peak_job_memory", ctypes.c_size_t),
    ]


@contextmanager
def own_process(binary, arguments, workspace, environment):
    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel32.CreateJobObjectW.argtypes = [ctypes.c_void_p, wintypes.LPCWSTR]
    kernel32.CreateJobObjectW.restype = wintypes.HANDLE
    kernel32.SetInformationJobObject.argtypes = [
        wintypes.HANDLE, ctypes.c_int, ctypes.c_void_p, wintypes.DWORD,
    ]
    kernel32.AssignProcessToJobObject.argtypes = [wintypes.HANDLE, wintypes.HANDLE]
    kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
    job = kernel32.CreateJobObjectW(None, None)
    require(job, "Windows process job could not be created")
    child = None
    try:
        limits = ExtendedJobLimits()
        limits.basic.flags = 0x2000  # JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        require(kernel32.SetInformationJobObject(job, 9, ctypes.byref(limits), ctypes.sizeof(limits)),
                "Windows process cleanup could not be configured")
        child = subprocess.Popen(
            [str(binary), *arguments], cwd=workspace, env=environment,
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
            creationflags=subprocess.CREATE_NO_WINDOW,
        )
        # Use the owned CPython process handle, not a lookup by reusable PID.
        require(kernel32.AssignProcessToJobObject(job, int(child._handle)),
                "CLI child could not be confined to its Windows process job")
        yield child
    finally:
        kernel32.CloseHandle(job)
        if child is not None:
            if child.poll() is None:
                child.kill()
                child.wait(timeout=CLEANUP_TIMEOUT)
            child.stdin.close()
            child.stdout.close()


class RejectOutbound(BaseHTTPRequestHandler):
    def reject(self):
        self.server.attempts += 1
        self.send_response(502)
        self.send_header("Connection", "close")
        self.end_headers()

    do_CONNECT = do_GET = do_POST = do_HEAD = do_PUT = do_PATCH = do_DELETE = do_OPTIONS = reject

    def log_message(self, _format, *_args):
        pass


@contextmanager
def outbound_guard():
    with ThreadingHTTPServer(("127.0.0.1", 0), RejectOutbound) as server:
        server.attempts = 0
        serving = Thread(target=server.serve_forever, daemon=True)
        serving.start()
        try:
            yield server
        finally:
            server.shutdown()
            serving.join(CLEANUP_TIMEOUT)


def fresh_profile(case_directory, proxy):
    profile = case_directory / "codex-home"
    workspace = case_directory / "workspace"
    synthetic_user = case_directory / "user"
    roaming = synthetic_user / "roaming"
    local = synthetic_user / "local"
    temp = synthetic_user / "tmp"
    for directory in (profile, workspace, roaming, local, temp):
        directory.mkdir(parents=True)
    (profile / "config.toml").write_text(
        'approval_policy = "never"\n'
        'sandbox_mode = "read-only"\n'
        'cli_auth_credentials_store = "file"\n'
        'mcp_oauth_credentials_store = "file"\n'
        f'openai_base_url = "{proxy}/v1"\n'
        f'chatgpt_base_url = "{proxy}/backend-api"\n'
        '[features]\nplugins = false\napps = false\nrespect_system_proxy = true\n'
        '[analytics]\nenabled = false\n', encoding="utf-8",
    )
    environment = {key: value for key, value in os.environ.items() if key.upper() in SYSTEM_ENV}
    environment.update(
        CODEX_HOME=str(profile), CODEX_SQLITE_HOME=str(profile), USERPROFILE=str(synthetic_user),
        HOME=str(synthetic_user), APPDATA=str(roaming), LOCALAPPDATA=str(local), TMP=str(temp),
        TEMP=str(temp), HTTP_PROXY=proxy, HTTPS_PROXY=proxy, ALL_PROXY=proxy, RUST_LOG="error",
    )
    return profile, workspace, environment


def check_requirements(data):
    require(isinstance(data, dict), "requirements response was not an object")
    require("requirements" in data and data["requirements"] is None,
            "pristine signed-out profile returned unexpected requirements")
    require(data.get("supportsIndependentSpeedModes") is True,
            "native speed-mode policy capability was absent")


def print_startup_config(child, version):
    stdout, _ = child.communicate(input=b"", timeout=CASE_TIMEOUT)
    require(child.returncode == 0, "native print startup exited unsuccessfully")
    require(len(stdout) <= MAX_LINE, "unexpected native print startup output size")
    result = json.loads(stdout)
    require(isinstance(result, dict) and result.get("appServerVersion") == version,
            "native print startup version mismatch")
    check_requirements(result.get("configRequirements"))


class JsonPipe:
    def __init__(self, child):
        self.child = child
        self.responses = queue.Queue(maxsize=128)
        self.deadline = time.monotonic() + CASE_TIMEOUT
        self.reader = Thread(target=self.read, daemon=True)
        self.reader.start()

    def read(self):
        try:
            while True:
                line = self.child.stdout.readline(MAX_LINE + 1)
                self.responses.put_nowait(line)
                if not line or len(line) > MAX_LINE:
                    break
        except (OSError, ValueError, queue.Full):
            # The controlling thread bounds every wait and never publishes raw I/O.
            pass

    def remaining(self):
        remaining = self.deadline - time.monotonic()
        require(remaining > 0, "native protocol case timed out")
        return remaining

    def send(self, message):
        self.child.stdin.write(json.dumps(message).encode("utf-8") + b"\n")
        self.child.stdin.flush()

    def request(self, request_id, method, params=None):
        message = {"id": request_id, "method": method}
        if params is not None:
            message["params"] = params
        self.send(message)
        while True:
            line = self.responses.get(timeout=self.remaining())
            require(0 < len(line) <= MAX_LINE, "JSON-RPC stream ended early or exceeded size limit")
            reply = json.loads(line)
            require(isinstance(reply, dict), "JSON-RPC message was not an object")
            if reply.get("id") == request_id:
                return reply
            require("id" not in reply and "method" in reply, "unexpected JSON-RPC message")

    def finish(self):
        self.child.stdin.close()
        wait = min(CLEANUP_TIMEOUT, self.remaining())
        require(self.child.wait(timeout=wait) == 0, "CLI child did not exit cleanly after EOF")
        self.reader.join(timeout=wait)
        require(not self.reader.is_alive(), "JSON-RPC child left its stdout pipe open")


def check_oauth(child, version):
    pipe = JsonPipe(child)
    reply = pipe.request(1, "configRequirements/read")
    result = reply.get("result")
    require(isinstance(result, dict) and result.get("appServerVersion") == version,
            "native OAuth startup policy version mismatch")
    check_requirements(result)
    reply = pipe.request(2, "account/read", {})
    error = reply.get("error")
    require(isinstance(error, dict) and error.get("code") == -32601 and "result" not in reply,
            "native startup OAuth allowed a persistent account method")
    pipe.finish()


def check_persistent(child, version, profile, client_info):
    pipe = JsonPipe(child)
    result = pipe.request(1, "initialize", {"clientInfo": client_info}).get("result")
    require(isinstance(result, dict), "persistent initialize failed")
    agent = result.get("userAgent")
    require(isinstance(agent, str) and agent.startswith(f"{client_info['name']}/{version} "),
            "persistent App Server did not report the expected runtime version")
    home = result.get("codexHome")
    require(isinstance(home, str) and Path(home).resolve() == profile,
            "persistent App Server did not confirm the isolated CODEX_HOME")
    pipe.send({"method": "initialized"})
    result = pipe.request(2, "account/read", {"refreshToken": False}).get("result")
    require(isinstance(result, dict) and result.get("requiresOpenaiAuth") is True
            and all(key in result and result[key] is None for key in ("account", "userId", "workspaceRouting")),
            "persistent signed-out account contract mismatch")
    check_requirements(pipe.request(3, "configRequirements/read").get("result"))
    pipe.finish()


def validate_path(path):
    flags = path.lstat().st_file_attributes
    require(path.resolve(strict=True) == path and not flags & stat.FILE_ATTRIBUTE_REPARSE_POINT,
            "the binary or output parent is linked or redirected")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--codex", required=True, type=Path)
    parser.add_argument("--sha256", required=True)
    parser.add_argument("--output-dir", required=True, type=Path)
    parser.add_argument("--version", default="0.177.1")
    parser.add_argument("--desktop-client-version", default="26.1209.22210")
    args = parser.parse_args()
    require(os.name == "nt", "this gate requires Windows")
    require(re.fullmatch(r"[a-fA-F0-9]{64}", args.sha256), "invalid expected candidate SHA-256")
    require(re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", args.version), "invalid App Server version")
    require(re.fullmatch(r"[0-9]+(?:\.[0-9]+){2,3}", args.desktop_client_version),
            "invalid Desktop client version")
    binary = Path(os.path.abspath(args.codex))
    output = Path(os.path.abspath(args.output_dir))
    validate_path(binary)
    validate_path(output.parent)
    require(binary.name.lower() == "codex.exe" and binary.is_file(), "expected codex.exe")
    require(output.parent.is_dir(), "expected an existing output parent")
    protected = [Path.home() / ".codex"]
    for key in ("CODEX_HOME", "CODEX_ELECTRON_USER_DATA_PATH"):
        if value := os.environ.get(key):
            protected.append(Path(os.path.abspath(value)))
    require(not any(output.is_relative_to(path) for path in protected), "output is in a protected profile")
    with binary.open("rb") as stream:
        fingerprint = hashlib.file_digest(stream, "sha256").hexdigest()
    require(fingerprint == args.sha256.lower(), "candidate SHA-256 mismatch")
    output.mkdir()
    client_info = {"name": "codex_desktop", "title": "Codex Desktop", "version": args.desktop_client_version}
    encoded_client = json.dumps(client_info, separators=(",", ":"))
    cases = (
        ("print-startup-config", ("--print-startup-config", "--startup-client-info", encoded_client)),
        ("startup-oauth", ("--startup-oauth", "--startup-client-info", encoded_client)),
        ("persistent-app-server", ()),
    )
    results = {}
    with outbound_guard() as guard:
        for case, suffix in cases:
            profile, workspace, environment = fresh_profile(output / case, f"http://127.0.0.1:{guard.server_port}")
            try:
                with own_process(binary, (*BOOTSTRAP, *suffix), workspace, environment) as child:
                    if case == "print-startup-config":
                        print_startup_config(child, args.version)
                    elif case == "startup-oauth":
                        check_oauth(child, args.version)
                    else:
                        check_persistent(child, args.version, profile, client_info)
                require(not (profile / "auth.json").exists(), "pristine case wrote auth.json")
                results[case] = {"outcome": "pass", "exitCode": 0}
            except GateFailure as error:
                results[case] = {"outcome": "fail", "reason": str(error)}
            except (OSError, ValueError, subprocess.TimeoutExpired, queue.Empty) as error:
                results[case] = {"outcome": "fail", "reason": type(error).__name__}
    passed = guard.attempts == 0 and all(row["outcome"] == "pass" for row in results.values())
    receipt = {
        "schemaVersion": 1,
        "observedAtUtc": datetime.now(timezone.utc).isoformat(),
        "candidateSha256": fingerprint,
        "expectedAppServerVersion": args.version,
        "desktopStartupClientVersion": args.desktop_client_version,
        "scope": "isolated_signed_out_native_cli",
        "cases": results,
        "outboundGuardAttempts": guard.attempts,
        "passed": passed,
    }
    with (output / "receipt.json").open("x", encoding="utf-8", newline="\n") as stream:
        json.dump(receipt, stream, indent=2)
        stream.write("\n")
    print(json.dumps(receipt))
    return 0 if passed else 1


if __name__ == "__main__":
    try:
        sys.exit(main())
    except GateFailure as error:
        sys.exit(str(error))
    except (OSError, ValueError) as error:
        sys.exit(type(error).__name__)
