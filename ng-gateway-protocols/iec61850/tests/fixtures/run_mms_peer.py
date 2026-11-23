"""Build and exercise an explicitly provided external libIEC61850 checkout.

Test-only native peer, not linked into the Rust library. Check out v1.6.1 in /tmp:
  git clone --depth 1 --branch v1.6.1 https://github.com/mz-automation/libiec61850.git /tmp/ng-iec61850-independent-peer
  python3 tests/fixtures/run_mms_peer.py /tmp/ng-iec61850-independent-peer all
The checkout's GPL-3.0-or-later code and generated binaries remain outside this
repository. Only our small application of its public APIs lives next to this file.
"""
from pathlib import Path
from collections import deque
import json
import os
import select
import shutil
import shlex
import signal
import socket
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Thread

PIN = 'a13961110b8238d2d8ea577c1fb7592ba3017ad8'
server_drainers = {}
server_tails = {}
server_events = {}
server_event_overflow = {}


def drain_server(process):
    tails = (deque(maxlen=24), deque(maxlen=24))
    events = []
    server_events[process] = events
    server_event_overflow[process] = False
    threads = []
    for index, (pipe, tail) in enumerate(zip((process.stdout, process.stderr), tails)):
        def drain(stream=pipe, retained=tail, capture_events=index == 0):
            try:
                for line in stream:
                    line = line.rstrip()
                    retained.append(line[-2048:])
                    if capture_events and line.startswith(('CO_WAIT_START ', 'CO_WAIT_DONE ', 'RCB_GET ')):
                        if len(events) < 1024:
                            events.append(line)
                        else:
                            server_event_overflow[process] = True
            finally:
                stream.close()
        thread = Thread(target=drain, name=f'iec-peer-{process.pid}-drain', daemon=True)
        thread.start()
        threads.append(thread)
    server_tails[process] = tails
    server_drainers[process] = threads


SOURCE = Path(sys.argv[1]).resolve()
FIXTURES = Path(__file__).resolve().parent
CRATE = FIXTURES.parent.parent
PRODUCT_ROOT = CRATE.parent.parent
TARGETS = {'ng-proto-iec61850': ['--test', 'mms_peer'], 'ng-driver-iec61850': ['--lib']}


def build_test_executable(package):
    print(f'Building {package} release test executable before starting reference peers', flush=True)
    command = ['cargo', 'test', '--locked', '--offline', '--release', '-p', package, *TARGETS[package], '--no-run', '--message-format=json']
    compiled = subprocess.run(command, cwd=CRATE, stdout=subprocess.PIPE, stderr=sys.stderr, text=True)
    if compiled.returncode != 0:
        raise RuntimeError(f'{package} test executable build failed with status {compiled.returncode}')
    executables = [
        message['executable']
        for line in compiled.stdout.splitlines()
        if (message := json.loads(line)).get('reason') == 'compiler-artifact' and message.get('executable')
    ]
    if len(executables) != 1 or not Path(executables[0]).is_file():
        raise RuntimeError(f'{package} produced {len(executables)} test executables, expected one')
    return executables[0]


if PRODUCT_ROOT in SOURCE.parents or SOURCE == PRODUCT_ROOT:
    raise SystemExit('The reference implementation must remain outside the product crate')
actual = subprocess.check_output(['git', '-C', str(SOURCE), 'rev-parse', 'HEAD'], text=True).strip()
if actual != PIN:
    raise SystemExit(f'Unexpected reference commit {actual}; expected {PIN}')
if subprocess.check_output(
    ['git', '-C', str(SOURCE), 'status', '--porcelain', '--untracked-files=all'],
    text=True,
):
    raise SystemExit('The pinned reference checkout contains local changes or untracked files')
build = SOURCE / 'build'
subprocess.run(['cmake', '-S', str(SOURCE), '-B', str(build), '-DBUILD_EXAMPLES=ON', '-DCONFIG_INCLUDE_GOOSE_SUPPORT=OFF', '-DCONFIG_IEC61850_L2_GOOSE=OFF', '-DCONFIG_IEC61850_L2_SMV=OFF', '-DCONFIG_IEC61850_R_GOOSE=OFF', '-DCONFIG_IEC61850_R_SMV=OFF', '-DCONFIG_MMS_RAW_MESSAGE_LOGGING=ON'], check=True, timeout=60)
subprocess.run(['cmake', '--build', str(build), '--target', 'iec61850', '-j', '4'], check=True, timeout=120)
flags = (build / 'examples/server_example_simple/CMakeFiles/server_example_simple.dir/flags.make').read_text()
includes = shlex.split(next(line.split('=', 1)[1] for line in flags.splitlines() if line.startswith('C_INCLUDES =')))
peer = build / 'mms-test-peer'
subprocess.run(['cc', '-std=c11', '-Wall', '-Wextra', '-Werror', *includes, str(FIXTURES / 'mms_peer_driver.c'), str(SOURCE / 'examples/server_example_simple/static_model.c'), str(build / 'src/libiec61850.a'), str(build / 'hal/libhal.a'), '-lpthread', '-lm', '-o', str(peer)], check=True, timeout=60)
requested_package = sys.argv[2] if len(sys.argv) > 2 else 'ng-proto-iec61850'
selected = list(TARGETS) if requested_package == 'all' else [requested_package]
if any(package not in TARGETS for package in selected):
    raise RuntimeError('Unsupported test package')
test_executables = {package: build_test_executable(package) for package in selected}
with socket.socket() as reservation:
    reservation.bind(('127.0.0.1', 0))
    port = reservation.getsockname()[1]
server = subprocess.Popen([str(peer), 'server', str(port)], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
servers = [server]
try:
    if not select.select([server.stdout], [], [], 5)[0] or server.stdout.readline().strip() != 'READY':
        raise RuntimeError('The reference server did not become ready')
    drain_server(server)
    with socket.socket() as reservation:
        reservation.bind(('127.0.0.1', 0))
        hidden_port = reservation.getsockname()[1]
    hidden = subprocess.Popen([str(peer), 'server-hidden', str(hidden_port)], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    servers.append(hidden)
    if not select.select([hidden.stdout], [], [], 5)[0] or hidden.stdout.readline().strip() != 'READY':
        raise RuntimeError('The directory-filtered reference server did not become ready')
    drain_server(hidden)
    editions = [('ed2', port)]
    for edition, mode in [('ed1', 'server-ed1'), ('ed21', 'server-ed21')]:
        with socket.socket() as reservation:
            reservation.bind(('127.0.0.1', 0))
            edition_port = reservation.getsockname()[1]
        edition_server = subprocess.Popen([str(peer), mode, str(edition_port)], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        servers.append(edition_server)
        if not select.select([edition_server.stdout], [], [], 5)[0] or edition_server.stdout.readline().strip() != 'READY':
            raise RuntimeError(f'The {edition} reference server did not become ready')
        drain_server(edition_server)
        editions.append((edition, edition_port))
    report_editions = {}
    preflight_editions = {}
    activation_editions = {}
    for edition, mode in [('ed1', 'server-report-ed1'), ('ed2', 'server-report'), ('ed21', 'server-report-ed21')]:
        with socket.socket() as reservation:
            reservation.bind(('127.0.0.1', 0))
            report_port = reservation.getsockname()[1]
        report_server = subprocess.Popen([str(peer), mode, str(report_port)], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        servers.append(report_server)
        if not select.select([report_server.stdout], [], [], 5)[0] or report_server.stdout.readline().strip() != 'READY':
            raise RuntimeError(f'The {edition} reporting server did not become ready')
        drain_server(report_server)
        capture = subprocess.run([str(peer), 'capture-report', str(report_port)], capture_output=True, text=True, timeout=10)
        if capture.returncode != 0 or 'received=a3' not in capture.stdout:
            raise RuntimeError(f'{edition} independent report exchange failed: {capture.stderr}')
        unbuffered = subprocess.run([str(peer), 'capture-urcb', str(report_port)], capture_output=True, text=True, timeout=10)
        if unbuffered.returncode != 0 or 'received=a3' not in unbuffered.stdout:
            raise RuntimeError(f'{edition} independent URCB exchange failed: {unbuffered.stderr}')
        report_editions[edition] = report_port
        print(f'Independent {edition} BRCB and URCB enabled and emitted InformationReport', flush=True)
        with socket.socket() as reservation:
            reservation.bind(('127.0.0.1', 0))
            preflight_port = reservation.getsockname()[1]
        preflight_server = subprocess.Popen([str(peer), mode, str(preflight_port)], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        servers.append(preflight_server)
        if not select.select([preflight_server.stdout], [], [], 5)[0] or preflight_server.stdout.readline().strip() != 'READY':
            raise RuntimeError(f'The {edition} preflight server did not become ready')
        drain_server(preflight_server)
        preflight_editions[edition] = preflight_port
        for kind in ('brcb', 'urcb'):
            with socket.socket() as reservation:
                reservation.bind(('127.0.0.1', 0))
                activation_port = reservation.getsockname()[1]
            activation_server = subprocess.Popen([str(peer), mode, str(activation_port)], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
            servers.append(activation_server)
            if not select.select([activation_server.stdout], [], [], 5)[0] or activation_server.stdout.readline().strip() != 'READY':
                raise RuntimeError(f'The {edition} {kind} activation server did not become ready')
            drain_server(activation_server)
            activation_editions[(edition, kind)] = activation_port
    for edition, mode in [('ed1', 'server-report-ed1'), ('ed2', 'server-report'), ('ed21', 'server-report-ed21')]:
        with socket.socket() as reservation:
            reservation.bind(('127.0.0.1', 0))
            lifecycle_port = reservation.getsockname()[1]
        lifecycle_server = subprocess.Popen([str(peer), mode, str(lifecycle_port)], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        servers.append(lifecycle_server)
        if not select.select([lifecycle_server.stdout], [], [], 5)[0] or lifecycle_server.stdout.readline().strip() != 'READY':
            raise RuntimeError(f'The {edition} RCB lifecycle server did not become ready')
        drain_server(lifecycle_server)
        for capture_mode, stages in [
            ('capture-rcb-lifecycle', ('stage=rcb_reservation_read', 'stage=rcb_anchor_read', 'stage=rcb_enabled_read')),
            ('capture-urcb-lifecycle', ('stage=rcb_reservation_read', 'stage=rcb_enabled_read')),
        ]:
            capture = subprocess.run([str(peer), capture_mode, str(lifecycle_port)], capture_output=True, text=True, timeout=12)
            if capture.returncode != 0 or any(stage not in capture.stdout for stage in stages) or 'received=a3' not in capture.stdout:
                raise RuntimeError(f'{edition} independent {capture_mode} failed: {capture.stderr}')
        print(f'Independent {edition} RCB reservation, readback, enable and GI completed', flush=True)
    gi_activation_editions = {}
    for edition in ('ed1', 'ed2', 'ed21'):
        with socket.socket() as reservation:
            reservation.bind(('127.0.0.1', 0))
            gi_port = reservation.getsockname()[1]
        gi_server = subprocess.Popen([str(peer), f'server-urcb-no-gi-{edition}', str(gi_port)], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        servers.append(gi_server)
        if not select.select([gi_server.stdout], [], [], 5)[0] or gi_server.stdout.readline().strip() != 'READY':
            raise RuntimeError(f'The {edition} GI-disabled URCB server did not become ready')
        drain_server(gi_server)
        capture = subprocess.run([str(peer), 'capture-urcb-enable-gi', str(gi_port)], capture_output=True, text=True, timeout=12)
        if capture.returncode != 0 or any(stage not in capture.stdout for stage in ('stage=rcb_trigger_write', 'stage=rcb_trigger_read', 'stage=rcb_enabled_read')) or 'received=a3' not in capture.stdout:
            raise RuntimeError(f'{edition} independent GI-trigger enable failed: {capture.stderr}')
        print(f'Independent {edition} URCB GI trigger activated and reported', flush=True)
        with socket.socket() as reservation:
            reservation.bind(('127.0.0.1', 0))
            activation_port = reservation.getsockname()[1]
        activation_server = subprocess.Popen([str(peer), f'server-urcb-no-gi-{edition}', str(activation_port)], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        servers.append(activation_server)
        if not select.select([activation_server.stdout], [], [], 5)[0] or activation_server.stdout.readline().strip() != 'READY':
            raise RuntimeError(f'The {edition} GI-trigger activation server did not become ready')
        drain_server(activation_server)
        gi_activation_editions[edition] = activation_port
    edition_ports = dict(editions)
    edition_addresses = {
        'NG_IEC61850_PEER_ED1_ADDR': f'127.0.0.1:{edition_ports["ed1"]}',
        'NG_IEC61850_PEER_ED2_ADDR': f'127.0.0.1:{edition_ports["ed2"]}',
        'NG_IEC61850_PEER_ED21_ADDR': f'127.0.0.1:{edition_ports["ed21"]}',
    }
    preflight_addresses = {
        'NG_IEC61850_PREFLIGHT_PEER_ED1_ADDR': f'127.0.0.1:{preflight_editions["ed1"]}',
        'NG_IEC61850_PREFLIGHT_PEER_ED2_ADDR': f'127.0.0.1:{preflight_editions["ed2"]}',
        'NG_IEC61850_PREFLIGHT_PEER_ED21_ADDR': f'127.0.0.1:{preflight_editions["ed21"]}',
    }
    control_flags = (build / 'examples/server_example_control/CMakeFiles/server_example_control.dir/flags.make').read_text()
    control_includes = shlex.split(next(line.split('=', 1)[1] for line in control_flags.splitlines() if line.startswith('C_INCLUDES =')))
    control_peer = build / 'control-test-peer'
    subprocess.run(['cc', '-std=c11', '-Wall', '-Wextra', '-Werror', *control_includes, str(FIXTURES / 'control_peer_driver.c'), str(SOURCE / 'examples/server_example_control/static_model.c'), str(build / 'src/libiec61850.a'), str(build / 'hal/libhal.a'), '-lpthread', '-lm', '-o', str(control_peer)], check=True, timeout=60)
    if 'ng-proto-iec61850' in selected:
        subprocess.run(['cargo', 'test', '--locked', '-p', 'ng-proto-iec61850', '--test', 'rcb'], cwd=CRATE, check=True, timeout=120)
        subprocess.run(['cargo', 'test', '--locked', '-p', 'ng-proto-iec61850', '--test', 'report'], cwd=CRATE, check=True, timeout=120)
        subprocess.run(['cargo', 'test', '--locked', '-p', 'ng-proto-iec61850', '--test', 'report_segments'], cwd=CRATE, check=True, timeout=120)
        subprocess.run(['cargo', 'test', '--locked', '-p', 'ng-proto-iec61850', '--test', 'control'], cwd=CRATE, check=True, timeout=120)
        subprocess.run(['cargo', 'test', '--locked', '-p', 'ng-proto-iec61850', '--test', 'control_operation'], cwd=CRATE, check=True, timeout=120)
        for control_edition in ('ed1', 'ed2', 'ed21'):
            with socket.socket() as reservation:
                reservation.bind(('127.0.0.1', 0))
                control_port = reservation.getsockname()[1]
            control_server = subprocess.Popen([str(control_peer), 'server', control_edition, str(control_port)], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
            servers.append(control_server)
            if not select.select([control_server.stdout], [], [], 5)[0] or control_server.stdout.readline().strip() != 'READY':
                raise RuntimeError(f'The {control_edition} control server did not become ready')
            drain_server(control_server)
            capture = subprocess.run([str(control_peer), 'capture', str(control_port)], capture_output=True, text=True, timeout=25)
            if capture.returncode != 0 or capture.stdout.count('received=a3') != 4 or 'captured_terminations=3' not in capture.stderr or 'stage=normal-cancel' not in capture.stdout or 'stage=enhanced-cancel' not in capture.stdout:
                raise RuntimeError(f'The {control_edition} independent control exchange failed: {capture.stderr}')
            capture_path = Path(f'/tmp/ng-iec61850-control-{control_edition}-live-capture.txt')
            capture_path.write_text(capture.stdout)
            print(f'Running pure control report classification against live {control_edition} termination frames', flush=True)
            subprocess.run(['cargo', 'test', '--locked', '-p', 'ng-proto-iec61850', '--test', 'control', 'live_independent_peer_control_terminations_keep_their_exact_wire_identity', '--', '--ignored', '--nocapture'], cwd=CRATE, env=dict(os.environ, NG_IEC61850_CONTROL_CAPTURE_PATH=str(capture_path), NG_IEC61850_PEER_EDITION=control_edition), check=True, timeout=120)
            control_server.send_signal(signal.SIGTERM)
            control_server.wait(timeout=5)
    for package in selected:
        for edition, selected_port in editions:
            stream_servers = []
            stream_address = {}
            if package == 'ng-driver-iec61850':
                with socket.socket() as reservation:
                    reservation.bind(('127.0.0.1', 0))
                    control_port = reservation.getsockname()[1]
                control_server = subprocess.Popen([str(control_peer), 'server', edition, str(control_port)], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
                servers.append(control_server)
                stream_servers.append(control_server)
                if not select.select([control_server.stdout], [], [], 5)[0] or control_server.stdout.readline().strip() != 'READY':
                    raise RuntimeError(f'The {edition} driver control server did not become ready')
                drain_server(control_server)
                stream_address['NG_IEC61850_CONTROL_PEER_ADDR'] = f'127.0.0.1:{control_port}'
                with socket.socket() as reservation:
                    reservation.bind(('127.0.0.1', 0))
                    many_port = reservation.getsockname()[1]
                many_control = subprocess.Popen([str(control_peer), 'server-operate-many', edition, str(many_port)], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
                servers.append(many_control)
                stream_servers.append(many_control)
                if not select.select([many_control.stdout], [], [], 5)[0] or many_control.stdout.readline().strip() != 'READY':
                    raise RuntimeError(f'The {edition} operate-many server did not become ready')
                drain_server(many_control)
                stream_address['NG_IEC61850_OPERATE_MANY_PEER_ADDR'] = f'127.0.0.1:{many_port}'
                with socket.socket() as reservation:
                    reservation.bind(('127.0.0.1', 0))
                    rejected_port = reservation.getsockname()[1]
                rejected_cancel = subprocess.Popen([str(control_peer), 'server-operate-many-cancel-rejected', edition, str(rejected_port)], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
                servers.append(rejected_cancel)
                stream_servers.append(rejected_cancel)
                if not select.select([rejected_cancel.stdout], [], [], 5)[0] or rejected_cancel.stdout.readline().strip() != 'READY':
                    raise RuntimeError(f'The {edition} rejected-Cancel server did not become ready')
                drain_server(rejected_cancel)
                stream_address['NG_IEC61850_CANCEL_REJECT_PEER_ADDR'] = f'127.0.0.1:{rejected_port}'
                for key in ('NG_IEC61850_CANCEL_REORDER_POLL_ADDR', 'NG_IEC61850_CANCEL_REORDER_REPORT_ADDR'):
                    with socket.socket() as reservation:
                        reservation.bind(('127.0.0.1', 0))
                        reorder_port = reservation.getsockname()[1]
                    reordered = subprocess.Popen([str(control_peer), 'server-operate-many-cancel-rejected', edition, str(reorder_port)], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
                    servers.append(reordered)
                    stream_servers.append(reordered)
                    if not select.select([reordered.stdout], [], [], 5)[0] or reordered.stdout.readline().strip() != 'READY':
                        raise RuntimeError(f'The {edition} {key} peer did not become ready')
                    drain_server(reordered)
                    stream_address[key] = f'127.0.0.1:{reorder_port}'
                with socket.socket() as reservation:
                    reservation.bind(('127.0.0.1', 0))
                    delayed_port = reservation.getsockname()[1]
                delayed_control = subprocess.Popen([str(control_peer), 'server-delayed', edition, str(delayed_port)], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
                servers.append(delayed_control)
                stream_servers.append(delayed_control)
                if not select.select([delayed_control.stdout], [], [], 5)[0] or delayed_control.stdout.readline().strip() != 'READY':
                    raise RuntimeError(f'The {edition} delayed control server did not become ready')
                drain_server(delayed_control)
                stream_address['NG_IEC61850_CONTROL_DELAYED_PEER_ADDR'] = f'127.0.0.1:{delayed_port}'
                for key in ('NG_IEC61850_STREAM_PEER_ADDR', 'NG_IEC61850_TWO_RCB_PEER_ADDR', 'NG_IEC61850_OWNER_PEER_ADDR', 'NG_IEC61850_READY_PEER_ADDR', 'NG_IEC61850_REJECT_PEER_ADDR', 'NG_IEC61850_TIMEOUT_PEER_ADDR', 'NG_IEC61850_HEALTH_PEER_ADDR', 'NG_IEC61850_HEALTH_LOSS_PEER_ADDR'):
                    with socket.socket() as reservation:
                        reservation.bind(('127.0.0.1', 0))
                        stream_port = reservation.getsockname()[1]
                    stream_server = subprocess.Popen([str(peer), f'server-stream-{edition}', str(stream_port)], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
                    servers.append(stream_server)
                    stream_servers.append(stream_server)
                    if not select.select([stream_server.stdout], [], [], 5)[0] or stream_server.stdout.readline().strip() != 'READY':
                        raise RuntimeError(f'The {edition} live report stream server did not become ready')
                    drain_server(stream_server)
                    stream_address[key] = f'127.0.0.1:{stream_port}'
                with socket.socket() as reservation:
                    reservation.bind(('127.0.0.1', 0))
                    segment_port = reservation.getsockname()[1]
                segment_server = subprocess.Popen([str(peer), f'server-segment-{edition}', str(segment_port)], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
                servers.append(segment_server)
                stream_servers.append(segment_server)
                if not select.select([segment_server.stdout], [], [], 5)[0] or segment_server.stdout.readline().strip() != 'READY':
                    raise RuntimeError(f'The {edition} segmented report server did not become ready')
                drain_server(segment_server)
                stream_address['NG_IEC61850_SEGMENT_PEER_ADDR'] = f'127.0.0.1:{segment_port}'
                with socket.socket() as reservation:
                    reservation.bind(('127.0.0.1', 0))
                    segment_loss_port = reservation.getsockname()[1]
                segment_loss_server = subprocess.Popen([str(peer), f'server-segment-{edition}', str(segment_loss_port)], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
                servers.append(segment_loss_server)
                stream_servers.append(segment_loss_server)
                if not select.select([segment_loss_server.stdout], [], [], 5)[0] or segment_loss_server.stdout.readline().strip() != 'READY':
                    raise RuntimeError(f'The {edition} segmented-loss server did not become ready')
                drain_server(segment_loss_server)
                stream_address['NG_IEC61850_SEGMENT_LOSS_PEER_ADDR'] = f'127.0.0.1:{segment_loss_port}'
                with socket.socket() as reservation:
                    reservation.bind(('127.0.0.1', 0))
                    segment_stream_port = reservation.getsockname()[1]
                segment_stream_server = subprocess.Popen([str(peer), f'server-segment-stream-{edition}', str(segment_stream_port)], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
                servers.append(segment_stream_server)
                stream_servers.append(segment_stream_server)
                if not select.select([segment_stream_server.stdout], [], [], 5)[0] or segment_stream_server.stdout.readline().strip() != 'READY':
                    raise RuntimeError(f'The {edition} segmented stream server did not become ready')
                drain_server(segment_stream_server)
                stream_address['NG_IEC61850_SEGMENT_STREAM_PEER_ADDR'] = f'127.0.0.1:{segment_stream_port}'
                stream_address['NG_IEC61850_SEGMENT_STREAM_PEER_PID'] = str(segment_stream_server.pid)
                with socket.socket() as reservation:
                    reservation.bind(('127.0.0.1', 0))
                    buffered_segment_port = reservation.getsockname()[1]
                buffered_segment_server = subprocess.Popen([str(peer), f'server-segment-buffered-{edition}', str(buffered_segment_port)], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
                servers.append(buffered_segment_server)
                stream_servers.append(buffered_segment_server)
                if not select.select([buffered_segment_server.stdout], [], [], 5)[0] or buffered_segment_server.stdout.readline().strip() != 'READY':
                    raise RuntimeError(f'The {edition} buffered segment server did not become ready')
                drain_server(buffered_segment_server)
                stream_address['NG_IEC61850_SEGMENT_BRCB_PEER_ADDR'] = f'127.0.0.1:{buffered_segment_port}'
                with socket.socket() as reservation:
                    reservation.bind(('127.0.0.1', 0))
                    buffered_stream_port = reservation.getsockname()[1]
                buffered_stream_server = subprocess.Popen([str(peer), f'server-segment-buffered-stream-{edition}', str(buffered_stream_port)], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
                servers.append(buffered_stream_server)
                stream_servers.append(buffered_stream_server)
                if not select.select([buffered_stream_server.stdout], [], [], 5)[0] or buffered_stream_server.stdout.readline().strip() != 'READY':
                    raise RuntimeError(f'The {edition} buffered stream server did not become ready')
                drain_server(buffered_stream_server)
                stream_address['NG_IEC61850_SEGMENT_BRCB_STREAM_PEER_ADDR'] = f'127.0.0.1:{buffered_stream_port}'
                stream_address['NG_IEC61850_SEGMENT_BRCB_STREAM_PEER_PID'] = str(buffered_stream_server.pid)
                with socket.socket() as reservation:
                    reservation.bind(('127.0.0.1', 0))
                    overflow_port = reservation.getsockname()[1]
                overflow_server = subprocess.Popen([str(peer), f'server-segment-buffered-overflow-{edition}', str(overflow_port)], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
                servers.append(overflow_server)
                stream_servers.append(overflow_server)
                if not select.select([overflow_server.stdout], [], [], 5)[0] or overflow_server.stdout.readline().strip() != 'READY':
                    raise RuntimeError(f'The {edition} overflow server did not become ready')
                drain_server(overflow_server)
                stream_address['NG_IEC61850_BRCB_OVERFLOW_PEER_ADDR'] = f'127.0.0.1:{overflow_port}'
                stream_address['NG_IEC61850_BRCB_OVERFLOW_PEER_PID'] = str(overflow_server.pid)
                if edition != 'ed1':
                    with socket.socket() as reservation:
                        reservation.bind(('127.0.0.1', 0))
                        busy_port = reservation.getsockname()[1]
                    busy_server = subprocess.Popen([str(peer), f'server-segment-buffered-{edition}', str(busy_port)], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
                    servers.append(busy_server)
                    stream_servers.append(busy_server)
                    if not select.select([busy_server.stdout], [], [], 5)[0] or busy_server.stdout.readline().strip() != 'READY':
                        raise RuntimeError(f'The {edition} busy BRCB server did not become ready')
                    drain_server(busy_server)
                    stream_address['NG_IEC61850_BUSY_BRCB_PEER_ADDR'] = f'127.0.0.1:{busy_port}'
                for suffix, key in [('middle', 'NG_IEC61850_BRCB_MIDDLE_LOSS_ADDR'), ('final', 'NG_IEC61850_BRCB_FINAL_LOSS_ADDR')]:
                    with socket.socket() as reservation:
                        reservation.bind(('127.0.0.1', 0))
                        loss_port = reservation.getsockname()[1]
                    loss_server = subprocess.Popen([str(peer), f'server-segment-buffered-{edition}', str(loss_port)], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
                    servers.append(loss_server)
                    stream_servers.append(loss_server)
                    if not select.select([loss_server.stdout], [], [], 5)[0] or loss_server.stdout.readline().strip() != 'READY':
                        raise RuntimeError(f'The {edition} {suffix} segment-loss server did not become ready')
                    drain_server(loss_server)
                    stream_address[key] = f'127.0.0.1:{loss_port}'
            parameter_addresses = {}
            if package == 'ng-driver-iec61850':
                for mode, key in [
                    ('server-parameter', 'NG_IEC61850_PARAMETER_PEER_ADDR'),
                    ('server-stream-parameter', 'NG_IEC61850_PARAMETER_REPORT_PEER_ADDR'),
                ]:
                    with socket.socket() as reservation:
                        reservation.bind(('127.0.0.1', 0))
                        parameter_port = reservation.getsockname()[1]
                    suffix = '' if edition == 'ed2' else f'-{edition}'
                    parameter_server = subprocess.Popen([str(peer), mode + suffix, str(parameter_port)], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
                    servers.append(parameter_server)
                    stream_servers.append(parameter_server)
                    if not select.select([parameter_server.stdout], [], [], 5)[0] or parameter_server.stdout.readline().strip() != 'READY':
                        raise RuntimeError(f'The {edition} {mode} peer did not become ready')
                    drain_server(parameter_server)
                    parameter_addresses[key] = f'127.0.0.1:{parameter_port}'
            print(f'Running {package} against independent IEC 61850 {edition} server', flush=True)
            skip = ['--skip', 'reference_peer_mixed_editions_have_independent_live_associations', '--skip', 'reference_peer_mixed_editions_report_preflight_is_isolated', '--skip', 'reference_peer_mixed_editions_have_independent_live_report_streams', '--skip', 'reference_peer_window_matrix_'] if package == 'ng-driver-iec61850' else []
            if package == 'ng-proto-iec61850':
                skip.extend(['--skip', 'live_independent_peer_control_terminations_keep_their_exact_wire_identity'])
            if package == 'ng-driver-iec61850' and edition == 'ed1':
                skip.extend(['--skip', 'reference_peer_positive_timed_reservation_does_not_let_a_second_client_take_the_brcb'])
            subprocess.run([test_executables[package], '--ignored', *skip, '--nocapture', '--test-threads=1'], cwd=CRATE, env=dict(os.environ, **edition_addresses, **stream_address, **parameter_addresses, NG_IEC61850_PEER_ADDR=f'127.0.0.1:{selected_port}', NG_IEC61850_HIDDEN_PEER_ADDR=f'127.0.0.1:{hidden_port}', NG_IEC61850_REPORT_PEER_ADDR=f'127.0.0.1:{report_editions[edition]}', NG_IEC61850_PREFLIGHT_PEER_ADDR=f'127.0.0.1:{preflight_editions[edition]}', NG_IEC61850_ACTIVATION_BRCB_PEER_ADDR=f'127.0.0.1:{activation_editions[(edition, "brcb")]}', NG_IEC61850_ACTIVATION_URCB_PEER_ADDR=f'127.0.0.1:{activation_editions[(edition, "urcb")]}', NG_IEC61850_ACTIVATION_URCB_NO_GI_PEER_ADDR=f'127.0.0.1:{gi_activation_editions[edition]}', NG_IEC61850_PEER_EDITION=edition), check=True, timeout=240)
            for stream_server in stream_servers:
                stream_server.send_signal(signal.SIGTERM)
                stream_server.wait(timeout=5)
            if package == 'ng-driver-iec61850':
                server_drainers[delayed_control][0].join(timeout=5)
                if server_drainers[delayed_control][0].is_alive() or server_event_overflow[delayed_control]:
                    raise RuntimeError(f'{edition} bounded delayed-control evidence drain did not finish')
                events = server_events[delayed_control]
                starts = [index for index, line in enumerate(events) if line.startswith('CO_WAIT_START ')]
                ends = [index for index, line in enumerate(events) if line.startswith('CO_WAIT_DONE ')]
                if len(starts) != 4 or len(ends) != 4 or any(
                    end <= start or not any(line.startswith('RCB_GET ') for line in events[start + 1:end])
                    for start, end in zip(starts, ends)
                ):
                    raise RuntimeError(f'{edition} RCB health was not observed during durable, normal, positive-late and negative-late enhanced terminations: {events}')
                print(f'Independent {edition} RCB health read interleaved with all four enhanced control cases', flush=True)
        if package == 'ng-driver-iec61850':
            print('Running three independent Edition associations concurrently', flush=True)
            subprocess.run([test_executables[package], 'reference_peer_mixed_editions_have_independent_live_associations', '--ignored', '--nocapture', '--test-threads=1'], cwd=CRATE, env=dict(os.environ, **edition_addresses), check=True, timeout=120)
            subprocess.run([test_executables[package], 'reference_peer_mixed_editions_report_preflight_is_isolated', '--ignored', '--nocapture', '--test-threads=1'], cwd=CRATE, env=dict(os.environ, **preflight_addresses), check=True, timeout=120)
            mixed_servers = []
            mixed_addresses = {}
            for edition in ('ed1', 'ed2', 'ed21'):
                with socket.socket() as reservation:
                    reservation.bind(('127.0.0.1', 0))
                    mixed_port = reservation.getsockname()[1]
                mixed_server = subprocess.Popen([str(peer), f'server-stream-{edition}', str(mixed_port)], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
                servers.append(mixed_server)
                mixed_servers.append(mixed_server)
                if not select.select([mixed_server.stdout], [], [], 5)[0] or mixed_server.stdout.readline().strip() != 'READY':
                    raise RuntimeError(f'The concurrent {edition} report server did not become ready')
                drain_server(mixed_server)
                mixed_addresses[f'NG_IEC61850_MIXED_REPORT_PEER_{edition.upper()}_ADDR'] = f'127.0.0.1:{mixed_port}'
            print('Running Ed1, Ed2 and Ed2.1 buffered report streams concurrently', flush=True)
            subprocess.run([test_executables[package], 'reference_peer_mixed_editions_have_independent_live_report_streams', '--ignored', '--nocapture', '--test-threads=1'], cwd=CRATE, env=dict(os.environ, **mixed_addresses), check=True, timeout=120)
            for mixed_server in mixed_servers:
                mixed_server.send_signal(signal.SIGTERM)
                mixed_server.wait(timeout=5)
    if requested_package == 'all':
        print('Building the complete release native cohort for real Core admission', flush=True)
        with TemporaryDirectory(prefix='ng-iec61850-cohort-') as temporary:
            receipt = Path(temporary) / 'cohort'
            subprocess.run([
                'cargo', 'xtask', 'build', '--profile', 'release', '--without-ui', '--no-deploy',
                '--cohort-path-file', str(receipt), '--', '--locked',
            ], cwd=PRODUCT_ROOT, check=True, timeout=1800)
            cohort = Path(receipt.read_text().removesuffix('\n'))
        metadata = json.loads(subprocess.check_output(['cargo', 'metadata', '--format-version=1', '--no-deps', '--locked'], cwd=PRODUCT_ROOT))
        packages = sorted(package['name'] for package in metadata['packages'] if package['name'] == 'ng-gateway-bin' or any('cdylib' in target['kind'] for target in package['targets']))
        context = {'schema': 1, 'packages': packages, 'profile': 'release', 'cargo_args': ['--locked']}
        extension = '.dylib' if sys.platform == 'darwin' else '.so' if sys.platform.startswith('linux') else None
        if extension is None:
            raise RuntimeError('Real Core native IEC acceptance requires Linux or macOS')
        library = cohort / f'libng_driver_iec61850{extension}'
        if not library.is_file():
            raise RuntimeError('The native cohort lacks the IEC dynamic library')
        for edition in ('ed1', 'ed2', 'ed21'):
            with socket.socket() as reservation:
                reservation.bind(('127.0.0.1', 0))
                core_port = reservation.getsockname()[1]
            core_server = subprocess.Popen([str(peer), f'server-stream-{edition}', str(core_port)], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
            servers.append(core_server)
            if not select.select([core_server.stdout], [], [], 5)[0] or core_server.stdout.readline().strip() != 'READY':
                raise RuntimeError(f'The {edition} native Core peer did not become ready')
            drain_server(core_server)
            print(f'Running real Core and native IEC report closure against {edition}', flush=True)
            environment = dict(os.environ, NG_GATEWAY_BUILD_CONTEXT=json.dumps(context, separators=(',', ':')), NG_IEC61850_CORE_PEER_ADDR=f'127.0.0.1:{core_port}', NG_IEC61850_NATIVE_PATH=str(library), NG_IEC61850_PEER_EDITION=edition)
            subprocess.run(['cargo', 'test', '--locked', '--release', '-j', '2', '-p', 'ng-gateway-core', '--lib', 'native_iec_report_gi_changes_dispatch_and_disconnect_stale_are_host_owned', '--', '--ignored', '--nocapture', '--test-threads=1'], cwd=PRODUCT_ROOT, env=environment, check=True, timeout=1800)
            core_server.send_signal(signal.SIGTERM)
            core_server.wait(timeout=5)
            with socket.socket() as reservation:
                reservation.bind(('127.0.0.1', 0))
                overflow_port = reservation.getsockname()[1]
            overflow_server = subprocess.Popen([str(peer), f'server-segment-buffered-overflow-{edition}', str(overflow_port)], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
            servers.append(overflow_server)
            if not select.select([overflow_server.stdout], [], [], 5)[0] or overflow_server.stdout.readline().strip() != 'READY':
                raise RuntimeError(f'The {edition} native Core overflow peer did not become ready')
            drain_server(overflow_server)
            print(f'Running real Core overflow, Stale and fresh GI recovery against {edition}', flush=True)
            environment = dict(os.environ, NG_GATEWAY_BUILD_CONTEXT=json.dumps(context, separators=(',', ':')), NG_IEC61850_CORE_OVERFLOW_PEER_ADDR=f'127.0.0.1:{overflow_port}', NG_IEC61850_CORE_OVERFLOW_PEER_PID=str(overflow_server.pid), NG_IEC61850_NATIVE_PATH=str(library), NG_IEC61850_PEER_EDITION=edition)
            subprocess.run(['cargo', 'test', '--locked', '--release', '-j', '2', '-p', 'ng-gateway-core', '--lib', 'native_iec_buffer_overflow_stales_then_recovers_only_after_a_new_gi', '--', '--ignored', '--nocapture', '--test-threads=1'], cwd=PRODUCT_ROOT, env=environment, check=True, timeout=1800)
            overflow_server.send_signal(signal.SIGTERM)
            overflow_server.wait(timeout=5)
finally:
    cleanup_errors = []
    for process in servers:
        if process.poll() is None:
            process.send_signal(signal.SIGTERM)
        try:
            if process in server_drainers:
                process.wait(timeout=20)
                for thread in server_drainers[process]:
                    thread.join(timeout=1)
                if any(thread.is_alive() for thread in server_drainers[process]):
                    cleanup_errors.append(f'Reference server {process.pid} output drain did not stop')
                errors = '\n'.join(server_tails[process][1])
            else:
                _, errors = process.communicate(timeout=10)
        except subprocess.TimeoutExpired:
            state = process.poll()
            sample_path = None
            if sys.platform == 'darwin' and shutil.which('sample'):
                candidate = Path(f'/tmp/ng-iec-peer-shutdown-hang-{process.pid}.txt')
                try:
                    sampled = subprocess.run(
                        ['sample', str(process.pid), '1', '-file', str(candidate)],
                        capture_output=True, text=True, timeout=8)
                    if sampled.returncode == 0:
                        sample_path = str(candidate)
                except (OSError, subprocess.TimeoutExpired):
                    pass
            process.kill()
            if process in server_drainers:
                process.wait()
                for thread in server_drainers[process]:
                    thread.join(timeout=1)
            else:
                process.communicate()
            tail = '\n'.join(server_tails.get(process, ([], []))[1])[-2048:]
            cleanup_errors.append(f'Reference server {process.pid} {process.args} did not confirm shutdown; state before kill={state}; stderr tail={tail}; sample={sample_path}')
            continue
        if process.returncode != 0:
            cleanup_errors.append(f'Reference server {process.pid} {process.args} cleanup failed: {process.returncode}: {errors}')
    if cleanup_errors:
        raise RuntimeError('; '.join(cleanup_errors))
