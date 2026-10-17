"""Exercise real 1- and 2-call MMS windows using an untouched pinned libIEC61850 source.

Only generated headers in separate /tmp build directories are changed. The
reference source checkout remains at its exact Git commit and clean.
"""

from pathlib import Path
import json
import os
import shlex
import signal
import subprocess
import sys
import time
import socket


PIN = 'a13961110b8238d2d8ea577c1fb7592ba3017ad8'
SOURCE = Path(sys.argv[1]).resolve()
FIXTURES = Path(__file__).resolve().parent
CRATE = FIXTURES.parent.parent
PROJECT = CRATE.parent.parent
TESTS = (
    'reference_peer_window_matrix_poll_never_sends_past_the_negotiated_window',
    'reference_peer_window_matrix_rcb_health_respects_the_last_control_slot',
)
EDITIONS = ('ed1', 'ed2', 'ed21')


def test_binary():
    command = [
        'cargo', 'test', '--locked', '--offline', '--release', '-p',
        'ng-driver-iec61850', '--lib', '--no-run', '--message-format=json',
    ]
    print('Building one release IEC driver test executable', flush=True)
    completed = subprocess.run(command, cwd=CRATE, stdout=subprocess.PIPE,
                               stderr=sys.stderr, text=True)
    if completed.returncode:
        raise RuntimeError(f'IEC driver test build failed: {completed.returncode}')
    executables = [
        message['executable']
        for line in completed.stdout.splitlines()
        if (message := json.loads(line)).get('reason') == 'compiler-artifact'
        and message.get('executable')
    ]
    if len(executables) != 1 or not Path(executables[0]).is_file():
        raise RuntimeError(f'expected one IEC driver test binary, got {len(executables)}')
    return executables[0]


def build_peer(window):
    build = Path(f'/tmp/ng-iec61850-window{window}-build')
    subprocess.run([
        'cmake', '-S', str(SOURCE), '-B', str(build), '-DBUILD_EXAMPLES=ON',
        '-DCONFIG_INCLUDE_GOOSE_SUPPORT=OFF', '-DCONFIG_IEC61850_L2_GOOSE=OFF',
        '-DCONFIG_IEC61850_L2_SMV=OFF', '-DCONFIG_IEC61850_R_GOOSE=OFF',
        '-DCONFIG_IEC61850_R_SMV=OFF', '-DCONFIG_MMS_RAW_MESSAGE_LOGGING=ON',
    ], check=True)
    header = build / 'config/stack_config.h'
    configured = header.read_text()
    original = '#define CONFIG_DEFAULT_MAX_SERV_OUTSTANDING_CALLING 5'
    variant = f'#define CONFIG_DEFAULT_MAX_SERV_OUTSTANDING_CALLING {window}'
    if configured.count(original) == 1:
        header.write_text(configured.replace(original, variant))
    elif configured.count(variant) != 1:
        raise RuntimeError('reference generated header has another calling-window definition')
    subprocess.run(['cmake', '--build', str(build), '--target', 'iec61850', '-j', '4'], check=True)
    if variant not in header.read_text():
        raise RuntimeError('CMake replaced the declared window variant during build')
    flags = (build / 'examples/server_example_control/CMakeFiles/server_example_control.dir/flags.make').read_text()
    includes = shlex.split(next(line.split('=', 1)[1] for line in flags.splitlines()
                                 if line.startswith('C_INCLUDES =')))
    peer = build / 'control-window-peer'
    subprocess.run([
        'cc', '-std=c11', '-Wall', '-Wextra', '-Werror', *includes,
        str(FIXTURES / 'control_peer_driver.c'),
        str(SOURCE / 'examples/server_example_control/static_model.c'),
        str(build / 'src/libiec61850.a'), str(build / 'hal/libhal.a'),
        '-lpthread', '-lm', '-o', str(peer),
    ], check=True)
    return peer, build


def run_case(peer, build, window, edition, test):
    with socket.socket() as reservation:
        reservation.bind(('127.0.0.1', 0))
        port = reservation.getsockname()[1]
    log = build / f'{edition}-{test}.server.log'
    with log.open('w') as writer:
        server = subprocess.Popen([str(peer), 'server-operate-many', edition, str(port)],
                                  stdout=writer, stderr=subprocess.STDOUT)
    try:
        with log.open('r') as reader:
            deadline = time.monotonic() + 5
            while True:
                line = reader.readline()
                if line.strip() == 'READY':
                    break
                if server.poll() is not None or time.monotonic() >= deadline:
                    raise RuntimeError(f'{edition} window-{window} peer did not become ready: {log}')
                time.sleep(0.01)
        environment = dict(os.environ,
                           NG_IEC61850_OPERATE_MANY_PEER_ADDR=f'127.0.0.1:{port}',
                           NG_IEC61850_PEER_EDITION=edition,
                           NG_IEC61850_WINDOW_MATRIX_SIZE=str(window))
        subprocess.run([TEST_BINARY, test, '--ignored', '--nocapture', '--test-threads=1'],
                       cwd=CRATE, env=environment, check=True, timeout=30)
    finally:
        server.send_signal(signal.SIGTERM)
        try:
            server.wait(timeout=5)
        except subprocess.TimeoutExpired as error:
            server.kill()
            server.wait()
            raise RuntimeError(f'{edition} window-{window} peer did not stop') from error
        if server.returncode:
            raise RuntimeError(f'{edition} window-{window} peer exited {server.returncode}: {log}')


if PROJECT in SOURCE.parents or SOURCE == PROJECT:
    raise SystemExit('Reference implementation must remain outside the product workspace')
actual = subprocess.check_output(['git', '-C', str(SOURCE), 'rev-parse', 'HEAD'], text=True).strip()
if actual != PIN:
    raise SystemExit(f'Reference commit {actual} differs from pinned {PIN}')
if subprocess.check_output(
    ['git', '-C', str(SOURCE), 'status', '--porcelain', '--untracked-files=all'],
    text=True,
):
    raise SystemExit('The pinned reference checkout contains local changes or untracked files')
TEST_BINARY = test_binary()
for window in (1, 2):
    peer, build = build_peer(window)
    for edition in EDITIONS:
        for test in TESTS:
            print(f'Running {test} against real {edition} window-{window} peer', flush=True)
            run_case(peer, build, window, edition, test)
print('12 window-matrix peer tests passed', flush=True)
