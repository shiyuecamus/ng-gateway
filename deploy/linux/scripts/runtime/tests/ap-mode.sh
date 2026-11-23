#!/usr/bin/env bash
set -euo pipefail

# Exercise actual AP scripts against isolated stateful native-command peers, never real NICs/services.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
python3 - "${SCRIPT_DIR}/.." <<'PY'
import fcntl
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

runtime = Path(sys.argv[1]).resolve()
peer = r'''#!/usr/bin/env python3
import fcntl
import json
import os
from pathlib import Path
import subprocess
import sys

path = Path(os.environ['AP_TEST_STATE'])
s = json.loads(path.read_text())
name = Path(sys.argv[0]).name
a = sys.argv[1:]
row = {'tool': name, 'argv': a}
s['calls'].append(row)

def save():
    path.write_text(json.dumps(s))

def fail():
    save()
    raise SystemExit(1)

def info(iface):
    v = s['interfaces'].get(iface)
    if v is None or s.get('info_failure') == iface:
        fail()
    print('Interface ' + iface)
    print('\tifindex ' + str(v['index']))
    print('\twdev ' + v['wdev'])
    print('\taddr ' + v['mac'])
    print('\ttype ' + v['type'])
    print('\twiphy ' + str(v['phy']))

if name == 'flock':
    fcntl.flock(int(a[-1]), fcntl.LOCK_EX | fcntl.LOCK_NB)
elif name == 'iw':
    if not a or a == ['dev']:
        for iface, v in s['interfaces'].items():
            print('phy#' + str(v['phy']))
            print('\tInterface ' + iface)
    elif a[0] == 'dev' and a[2:] == ['info']:
        info(a[1])
    elif a[0] == 'dev' and a[2:4] == ['interface', 'add']:
        sta, target = a[1], a[4]
        row['target'] = target
        if target in s['interfaces']:
            fail()
        v = s['interfaces'][sta]
        if s.get('create_failure') == 'before':
            fail()
        s['interfaces'][target] = dict(phy=v['phy'], index=30, wdev='0x300', mac=v['mac'], type='AP', physical=False)
        if s.get('create_failure') == 'unknown':
            fail()
    elif a[0] in ('dev', 'wdev'):
        target = a[1] if a[0] == 'dev' else next((k for k, v in s['interfaces'].items() if v['wdev'] == a[1]), None)
        row['target'] = target
        if target not in s['interfaces']:
            fail()
        v = s['interfaces'][target]
        if a[2:] == ['del']:
            if v['physical']:
                row['forbidden_physical_delete'] = True
                fail()
            if s.get('delete_failure'):
                fail()
            del s['interfaces'][target]
        elif a[2:4] == ['set', 'type']:
            if s.get('restore_type_failure') and a[4] == 'managed':
                fail()
            v['type'] = 'AP' if a[4] == '__ap' else a[4]
        else:
            raise RuntimeError(('Unexpected iw', a))
    else:
        raise RuntimeError(('Unexpected iw', a))
elif name == 'ip':
    if a[:1] == ['route']:
        print('default via 192.0.2.1 dev eth9')
    elif a[:2] == ['link', 'set']:
        target = a[3] if a[2] == 'dev' else a[2]
        row['target'] = target
        if target not in s['interfaces']:
            fail()
        if a[-1] == 'up' and s.get('up_failure') == target:
            fail()
        if 'address' in a:
            s['interfaces'][target]['mac'] = a[-1]
        else:
            s['interfaces'][target]['up'] = (a[-1] == 'up')
    elif a[:1] == ['addr']:
        target = a[a.index('dev') + 1]
        row['target'] = target
        if a[1] == 'flush':
            s['interfaces'][target]['address'] = None
        elif a[1] == 'add':
            s['interfaces'][target]['address'] = a[2]
        else:
            raise RuntimeError(('Unexpected ip addr', a))
    else:
        raise RuntimeError(('Unexpected ip', a))
elif name == 'nmcli':
    if a[:2] == ['device', 'set']:
        row['target'] = a[2]
        if s.get('nm_restore_failure') and a[-1] == 'yes':
            fail()
        s['interfaces'][a[2]]['managed'] = (a[-1] == 'yes')
    elif a[:2] == ['device', 'disconnect']:
        row['target'] = a[2]
    elif 'GENERAL.STATE' in a:
        print('30 (disconnected)')
    elif 'DEVICE,TYPE,STATE' in a:
        print('wlan0:wifi:disconnected')
    else:
        raise RuntimeError(('Unexpected nmcli', a))
elif name == 'iptables':
    if '-C' in a:
        fail()
elif name in ('sysctl', 'sleep'):
    pass
elif name == 'systemctl':
    action, unit = a[0], a[1]
    save()
    if action == 'start' and s.get('unit_failure') == unit:
        raise SystemExit(1)
    if unit == 'ng-gateway-ap-setup.service':
        script = 'ap-setup.sh' if action == 'start' else 'ap-teardown.sh'
        raise SystemExit(subprocess.run(['bash', str(Path(os.environ['AP_TEST_RUNTIME']) / script)], env=os.environ).returncode)
    raise SystemExit(0)
else:
    raise RuntimeError(('Unmocked native command', name, a))
save()
'''
results = []
with tempfile.TemporaryDirectory(prefix='ng-ap-mode-') as root:
    root = Path(root)
    tools = root / 'bin'
    tools.mkdir()
    executable = tools / 'native-peer'
    executable.write_text(peer)
    executable.chmod(0o700)
    for name in ['iw', 'ip', 'nmcli', 'iptables', 'sysctl', 'sleep', 'flock', 'systemctl']:
        (tools / name).symlink_to(executable)

    def fresh(name, mode='concurrent', **updates):
        case = root / name
        case.mkdir()
        state = dict(interfaces={
            'wlan0': dict(phy=0, index=10, wdev='0x10', mac='00:11:22:33:44:50', type='managed', physical=True, managed=True),
            'wlan9': dict(phy=9, index=19, wdev='0x90', mac='00:11:22:33:44:90', type='managed', physical=True, managed=True),
        }, calls=[])
        state.update(updates)
        statepath = case / 'state.json'
        statepath.write_text(json.dumps(state))
        env = dict(os.environ, PATH=str(tools) + os.pathsep + os.environ['PATH'],
                   AP_TEST_STATE=str(statepath), AP_TEST_RUNTIME=str(runtime), RUNTIME_DIRECTORY=str(case / 'owner'),
                   AP_MODE=mode, AP_EXCLUSIVE='true' if mode == 'exclusive' else 'false',
                   STA_IFACE='wlan0', AP_IFACE={'exclusive':'wlan0', 'dedicated_card':'wlan9'}.get(mode, 'wlan0_ap'),
                   UPLINK_IFACE='eth9', AP_IP='10.47.0.1', AP_PREFIX='24',
                   NM_AUTOCONNECT_TIMEOUT_SEC='1', NM_AUTOCONNECT_POLL_SEC='1')
        return statepath, env

    def state(path):
        return json.loads(path.read_text())

    def change(path, **fields):
        value = state(path)
        value.update(fields)
        path.write_text(json.dumps(value))

    def run(path, env, script='ap-setup.sh', success=True):
        answer = subprocess.run(['bash', str(runtime / script)], env=env, text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=20)
        row = dict(case=path.parent.name, script=script, exit_code=answer.returncode,
                   stdout=answer.stdout, stderr=answer.stderr, calls=state(path)['calls'],
                   interfaces=state(path)['interfaces'], owner_exists=(Path(env['RUNTIME_DIRECTORY']) / 'interface-owner').exists())
        results.append(row)
        assert (answer.returncode == 0) == success, json.dumps(row, indent=2)
        assert not any(c.get('forbidden_physical_delete') for c in row['calls']), json.dumps(row, indent=2)
        return row

    def assert_station_untouched(path):
        for call in state(path)['calls']:
            if call.get('target') == 'wlan0':
                assert call['tool'] not in ('ip', 'nmcli') and not (call['tool'] == 'iw' and 'set' in call['argv']), call
        assert state(path)['interfaces']['wlan0']['type'] == 'managed'

    path, env = fresh('dedicated', 'dedicated_card')
    run(path, env)
    assert (Path(env['RUNTIME_DIRECTORY']).stat().st_mode & 0o777) == 0o700
    assert ((Path(env['RUNTIME_DIRECTORY']) / 'interface-owner').stat().st_mode & 0o777) == 0o600
    assert state(path)['interfaces']['wlan9']['address'] == '10.47.0.1/24'
    assert state(path)['interfaces']['wlan9']['mac'] == '00:11:22:33:44:90'
    # A replaced ap-env must not redirect teardown to a new generation or to the STA.
    stop = dict(env, AP_MODE='exclusive', AP_EXCLUSIVE='true', AP_IFACE='wlan0')
    run(path, stop, 'ap-teardown.sh')
    assert state(path)['interfaces']['wlan9']['type'] == 'managed'
    assert state(path)['interfaces']['wlan9']['managed']
    assert not any('add' in c['argv'] or 'del' in c['argv'] for c in state(path)['calls'] if c['tool'] == 'iw')
    assert_station_untouched(path)

    for mode, iface in [('dedicated_card', 'wlan9'), ('exclusive', 'wlan0')]:
        path, env = fresh('unowned-physical-' + mode, mode)
        value = state(path)
        value['interfaces'][iface]['type'] = 'AP'
        path.write_text(json.dumps(value))
        row = run(path, env, success=False)
        assert not row['owner_exists'] and state(path)['interfaces'] == value['interfaces']
        assert not any(c['tool'] in ['ip', 'nmcli'] or (c['tool'] == 'iw' and 'set' in c['argv']) for c in state(path)['calls'])

    path, env = fresh('concurrent')
    run(path, env)
    assert state(path)['interfaces']['wlan0_ap']['mac'] == '02:11:22:33:44:51'
    run(path, env, 'ap-teardown.sh')
    assert 'wlan0_ap' not in state(path)['interfaces']
    assert any(c['argv'] == ['wdev','0x300','del'] for c in state(path)['calls'])
    assert_station_untouched(path)

    path, env = fresh('up-refused', up_failure='wlan0_ap')
    row = run(path, env, success=False)
    assert 'wlan0_ap' not in state(path)['interfaces'] and not row['owner_exists']
    assert_station_untouched(path)

    path, env = fresh('preexisting')
    before = state(path)
    before['interfaces']['wlan0_ap'] = dict(before['interfaces']['wlan9'], type='AP')
    path.write_text(json.dumps(before))
    row = run(path, env, success=False)
    assert not row['owner_exists'] and state(path)['interfaces'] == before['interfaces']
    assert_station_untouched(path)

    path, env = fresh('exclusive', 'exclusive')
    run(path, env)
    assert state(path)['interfaces']['wlan0']['type'] == 'AP'
    run(path, dict(env, DEFER_NM_HANDOFF='true'), 'ap-teardown.sh')
    assert state(path)['interfaces']['wlan0']['type'] == 'managed'
    assert not state(path)['interfaces']['wlan0']['managed']

    for mode, fields in [('', {}), ('false', {}), ('unavailable', {}), ('unknown', {}),
                         ('dedicated_card', {'AP_EXCLUSIVE':'true'}), ('exclusive', {'AP_IFACE':'wlan9'}),
                         ('concurrent', {'AP_IFACE':'wlan0'}), ('concurrent', {'AP_EXCLUSIVE':'garbage'})]:
        path, env = fresh('invalid-' + str(len(results)), mode)
        env.update(fields)
        run(path, env, success=False)
        assert not state(path)['calls'], state(path)

    path, env = fresh('same-phy-dedicated', 'dedicated_card')
    value = state(path)
    value['interfaces']['wlan9']['phy'] = 0
    path.write_text(json.dumps(value))
    row = run(path, env, success=False)
    assert not row['owner_exists'] and state(path)['interfaces'] == value['interfaces']
    assert_station_untouched(path)

    path, env = fresh('unknown-create', create_failure='unknown')
    row = run(path, env, success=False)
    assert row['owner_exists'] and 'wlan0_ap' in state(path)['interfaces']
    calls = len(state(path)['calls'])
    run(path, env, success=False)
    run(path, env, 'ap-teardown.sh', success=False)
    assert not any(c['tool'] == 'iw' for c in state(path)['calls'][calls:])
    assert_station_untouched(path)

    path, env = fresh('delete-refused')
    run(path, env)
    change(path, delete_failure=True)
    row = run(path, env, 'ap-teardown.sh', success=False)
    assert row['owner_exists']
    change(path, delete_failure=False)
    run(path, env, 'ap-teardown.sh')
    assert_station_untouched(path)

    path, env = fresh('name-reused')
    run(path, env)
    value = state(path)
    value['interfaces']['wlan0_ap'] = dict(value['interfaces']['wlan9'], type='AP')
    path.write_text(json.dumps(value))
    row = run(path, env, 'ap-teardown.sh', success=False)
    assert row['owner_exists'] and state(path)['interfaces'] == value['interfaces']
    assert_station_untouched(path)

    path, env = fresh('restore-refused', 'dedicated_card')
    run(path, env)
    change(path, restore_type_failure=True)
    row = run(path, env, 'ap-teardown.sh', success=False)
    assert row['owner_exists']
    change(path, restore_type_failure=False)
    run(path, env, 'ap-teardown.sh')
    assert_station_untouched(path)

    path, env = fresh('nm-handoff-refused', 'dedicated_card')
    run(path, env)
    change(path, nm_restore_failure=True)
    row = run(path, env, 'ap-teardown.sh', success=False)
    assert row['owner_exists']
    change(path, nm_restore_failure=False)
    run(path, env, 'ap-teardown.sh')
    assert_station_untouched(path)

    path, env = fresh('native-identity-unavailable', info_failure='wlan0_ap')
    row = run(path, env, success=False)
    assert row['owner_exists'] and 'wlan0_ap' in state(path)['interfaces']
    assert not any(c['tool'] == 'iw' and 'del' in c['argv'] for c in state(path)['calls'])
    assert_station_untouched(path)

    path, env = fresh('owner-operation-lock')
    directory = Path(env['RUNTIME_DIRECTORY'])
    directory.mkdir(mode=0o700)
    with (directory / 'lock').open('w') as locked:
        fcntl.flock(locked.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
        run(path, env, success=False)
    assert not any(c['tool'] in ['iw', 'ip', 'nmcli'] for c in state(path)['calls'])

    path, env = fresh('unowned-legacy-AP')
    value = state(path)
    value['interfaces']['wlan0_ap'] = dict(phy=0,index=30,wdev='0x300',mac='02:11:22:33:44:51',type='AP',physical=False)
    path.write_text(json.dumps(value))
    run(path, env, 'ap-teardown.sh', success=False)
    assert state(path)['interfaces'] == value['interfaces']
    assert_station_untouched(path)

    path, env = fresh('legacy-exclusive', 'exclusive')
    del env['AP_MODE']
    run(path, env)
    run(path, env, 'ap-teardown.sh')

    path, env = fresh('legacy-concurrent')
    del env['AP_MODE']
    run(path, env)
    run(path, env, 'ap-teardown.sh')
    assert_station_untouched(path)

    path, env = fresh('auto-hostapd-refused', 'exclusive', unit_failure='ng-gateway-hostapd.service')
    row = run(path, env, 'ap-auto-provision.sh', success=False)
    assert state(path)['interfaces']['wlan0']['type'] == 'managed' and not row['owner_exists']

    path, env = fresh('auto-dnsmasq-refused', 'exclusive', unit_failure='ng-gateway-dnsmasq.service')
    row = run(path, env, 'ap-auto-provision.sh', success=False)
    assert state(path)['interfaces']['wlan0']['type'] == 'managed' and not row['owner_exists']

    for mode in ['concurrent', 'dedicated_card']:
        path, env = fresh('auto-skips-' + mode, mode)
        run(path, env, 'ap-auto-provision.sh')
        assert not state(path)['calls']

print(json.dumps(dict(state='AP_MODE_NATIVE_COMMAND_PEER_SCOPED_PASS', temporary_root=str(root), cases=len({r['case'] for r in results}), invocations=len(results), results=results), indent=2))
PY
