#!/usr/bin/env python3
"""Exercise the actual bootstrap entry in private Linux mount/net/PID namespaces and stateful CLI peers."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import traceback

PEER = r'''#!/usr/bin/env python3
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import time

p=Path(os.environ['NG_BOOT_TEST_STATE'])
s=json.loads(p.read_text())
name=Path(sys.argv[0]).name
a=sys.argv[1:]
row={'tool':name,'argv':a}
s['calls'].append(row)
def save():p.write_text(json.dumps(s))
def fail(code=1):save();raise SystemExit(code)
def get(iface):
 if iface not in s['interfaces']:fail()
 return s['interfaces'][iface]
if name=='iw':
 if a==['dev']:
  for iface,v in s['interfaces'].items():print('phy#'+str(v['phy'])+'\n\tInterface '+iface)
 elif a[0]=='phy':
  assert a[1].startswith('phy')
  phy=int(a[1][len('phy'):])
  if s.get('phy_timeout'):time.sleep(30)
  if str(phy) not in s['phys']:fail()
  print(s['phys'][str(phy)])
 elif a[0]=='dev' and a[2:]==['info']:
  v=get(a[1]);print('Interface '+a[1]+'\n\tifindex '+str(v['index'])+'\n\twdev '+v['wdev']+'\n\taddr '+v['mac']+'\n\ttype '+v['type']+'\n\twiphy '+str(v['phy']))
 elif a[0]=='dev' and a[2:4]==['interface','add']:
  sta,target=a[1],a[4];row['target']=target
  if target in s['interfaces'] or s.get('create_failure'):fail()
  v=get(sta);s['interfaces'][target]=dict(phy=v['phy'],index=30,wdev='0x300',mac=v['mac'],type='AP',physical=False,managed=False)
 elif a[0] in ['dev','wdev']:
  target=a[1] if a[0]=='dev' else next((k for k,v in s['interfaces'].items() if v['wdev']==a[1]),None)
  row['target']=target;v=get(target)
  if a[2:]==['del']:
   if v['physical']:raise RuntimeError('physical interface deletion is forbidden')
   if s.get('delete_failure'):fail(23)
   del s['interfaces'][target]
  elif a[2:4]==['set','type']:v['type']='AP' if a[4]=='__ap' else a[4]
  else:raise RuntimeError(('iw',a))
 else:raise RuntimeError(('iw',a))
elif name=='nmcli':
 if 'DEVICE,TYPE,STATE' in a:
  for iface,v in s['interfaces'].items():
   if v['physical']:print(iface+':wifi:'+s.get('nm_state','connected'))
 elif 'DEVICE,STATE' in a:
  for iface,v in s['interfaces'].items():
   if v['physical']:print(iface+':'+s.get('nm_state','connected'))
 elif a[:2]==['device','set']:get(a[2])['managed']=(a[-1]=='yes');row['target']=a[2]
 elif a[:2]==['device','disconnect']:row['target']=a[2]
 else:raise RuntimeError(('nmcli',a))
elif name=='ip':
 if a[:1]==['route']:print('default via 192.0.2.254 dev eth9')
 elif a[:2]==['link','set']:
  target=a[3] if a[2]=='dev' else a[2];v=get(target);row['target']=target
  if 'address' in a:v['mac']=a[-1]
  else:v['up']=(a[-1]=='up')
 elif a[:1]==['addr']:
  target=a[a.index('dev')+1];row['target']=target;get(target)['address']=a[2] if a[1]=='add' else None
 else:raise RuntimeError(('ip',a))
elif name=='systemctl':
 action=a[0];unit=a[-1]
 if action=='daemon-reload':pass
 elif action=='is-active':
  active=s['active'].get(unit,False)
  if '--quiet' not in a:print('active' if active else 'inactive')
  if not active:fail(3)
 elif action=='is-enabled':
  enabled=s['enabled'].get(unit,False);print('enabled' if enabled else 'disabled')
  if not enabled:fail(1)
 elif action in ['enable','disable','reenable']:s['enabled'][unit]=(action!='disable')
 elif action=='mask':pass
 elif action in ['start','restart','stop']:
  if s.get('fail_unit')==unit and action in ['start','restart']:fail(17)
  script=None
  if unit=='ng-gateway-ap-setup.service':
   if action=='stop':script='ap-teardown.sh'
   elif not s['active'].get(unit):script='ap-setup.sh'
  elif unit=='ng-gateway-ap-auto.service' and action!='stop':script='ap-auto-provision.sh'
  if script:
   save();env=dict(os.environ,RUNTIME_DIRECTORY='/run/ng-gateway-ap')
   for line in Path('/var/lib/ng-gateway/ap/ap-env').read_text().splitlines():
    if '=' in line and not line.lstrip().startswith('#'):
     k,v=line.split('=',1);env[k.strip()]=v.strip().strip('"')
   result=subprocess.run(['bash',str(Path(os.environ['NG_BOOT_TEST_RUNTIME'])/script)],env=env)
   s=json.loads(p.read_text())
   if result.returncode:fail(result.returncode)
  s['active'][unit]=(action!='stop')
 else:raise RuntimeError(('systemctl',a))
elif name=='stat':
 if a[-1]=='/var/lib/ng-gateway/ap/.ap-config.intent' and s.get('intent_stat_failure'):
  s['intent_stat_failure']=False;fail(21)
 save();answer=subprocess.run(['/usr/bin/stat',*a]);s=json.loads(p.read_text())
 if answer.returncode:fail(answer.returncode)
elif name=='mv':
 target=a[-1];source=a[-2]
 publishing=target.startswith('/var/lib/ng-gateway/ap/') and '/.ap-bootstrap.' in source and '/old-' not in source
 if publishing and target.endswith('/hostapd.conf') and s.get('publication_failure'):
  s['publication_failure']=False
  if s.get('replace_published'):
   q=Path('/var/lib/ng-gateway/ap/ap-env');q.unlink();q.write_text('FOREIGN=preserve\n')
  fail(19)
 save();answer=subprocess.run(['/usr/bin/mv',*a]);s=json.loads(p.read_text())
 if answer.returncode:fail(answer.returncode)
 if publishing and target.endswith('/ap-env') and s.get('crash_after_first_publish'):
  save();os.kill(os.getppid(),signal.SIGKILL)
elif name in ['hostapd','dnsmasq','sysctl','sleep']:pass
elif name=='iptables':
 if '-C' in a:fail()
else:raise RuntimeError(('unexpected native peer',name,a))
save()
'''

CASES=['retained-exclusive', 'retained-dedicated', 'retained-concurrent', 'no-combinations', 'split-combinations', 'shared-one-slot', 'ap-vlan-only', 'fresh-concurrent', 'fresh-dedicated', 'invalid-mode', 'invalid-identity', 'malformed-env', 'oversized-env', 'partial-retained', 'setup-failed', 'hostapd-failed', 'dnsmasq-failed', 'stale-auto', 'publish-rollback', 'foreign-publish', 'crash-publish', 'private-secrets', 'pending-intent', 'running-force-refused', 'legacy-exclusive', 'same-phy-dedicated', 'retained-interface-drift', 'no-wireless', 'no-ap-role', 'shared-two-slot', 'multiline-combinations', 'large-phy', 'native-phy-timeout', 'intent-stat-failed', 'foreign-NM-rule', 'symlink-NM-rule', 'active-retained-owner', 'owner-generation-mismatch', 'owner-pending', 'cleanup-failed', 'degraded-owner']


def phy(roles,comb=None,channel=149):
    """Native capability text includes exact roles and independent combination alternatives."""
    value='Wiphy fixture\n\tSupported interface modes:\n'+''.join('\t\t* '+mode+'\n' for mode in roles)
    if comb is not None:value+='\tvalid interface combinations:\n'+comb+'\n'
    else:value+='\tinterface combinations are not supported\n'
    frequency=5745 if channel==149 else 2437
    return value+'\tFrequencies:\n\t\t* '+str(frequency)+'.0 MHz ['+str(channel)+'] (20.0 dBm)\n'


def config(mode):
    """Every persisted mode remains one complete retained configuration generation."""
    iface={'exclusive':'wlan0','dedicated_card':'wlan9','concurrent':'wlan0_ap'}[mode]
    return {'ap-env':f'AP_IFACE="{iface}"\nSTA_IFACE="wlan0"\nUPLINK_IFACE="eth9"\nAP_MODE="{mode}"\nAP_EXCLUSIVE="{str(mode=="exclusive").lower()}"\nAP_IP="192.0.2.1"\nAP_PREFIX="24"\nAP_DHCP_START="192.0.2.10"\nAP_DHCP_END="192.0.2.99"\n',
            'hostapd.conf':f'interface={iface}\nssid=test-only-retained\nwpa_passphrase=test-only-password\nhw_mode=a\nchannel=149\n',
            'dnsmasq-ap.conf':f'interface={iface}\ndhcp-range=192.0.2.10,192.0.2.99,12h\n'}


def inside(args):
    """All absolute production paths are private mounts before any bootstrap command runs."""
    assert os.geteuid()==0 and sys.platform=='linux'
    assert os.getpid()==1, 'the inner fixture requires its own PID namespace'
    assert {line.split(':')[0].strip() for line in Path('/proc/net/dev').read_text().splitlines() if ':' in line}=={'lo'}
    assert os.readlink('/proc/self/ns/net')!=args.outside_net
    assert os.readlink('/proc/self/ns/mnt')!=args.outside_mount
    with tempfile.TemporaryDirectory(prefix='ng-ap-bootstrap-case-') as directory:
        directory=Path(directory)
        native_awk=Path(shutil.which('awk')).resolve()
        def command(argv):subprocess.run(argv,check=True,stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True,timeout=15)
        command(['mount','--make-rprivate','/'])
        for target in ['/etc','/run','/var/lib']:
            command(['mount','-t','tmpfs','-o','size=16m,mode=755','tmpfs',target])
        Path('/etc/alternatives').mkdir()
        Path('/etc/alternatives/awk').symlink_to(native_awk)
        command(['awk','BEGIN {exit 0}'])
        for name,target in [('opt','/opt'),('units','/usr/lib/systemd/system'),('net','/sys/class/net')]:
            source=directory/name;source.mkdir();command(['mount','--bind',str(source),target])
        assert {line.split(':')[0].strip() for line in Path('/proc/net/dev').read_text().splitlines() if ':' in line}=={'lo'}
        combinations='\t\t* #{ managed } <= 1, #{ AP } <= 1, total <= 2, #channels <= 1'
        state={'interfaces':{
            'wlan0':dict(phy=0,index=10,wdev='0x10',mac='00:11:22:33:44:50',type='managed',physical=True,managed=True),
            'wlan9':dict(phy=9,index=19,wdev='0x90',mac='00:11:22:33:44:90',type='managed',physical=True,managed=True)},
            'phys':{'0':phy(['managed','AP'],combinations),'9':phy(['managed','AP'],None)},'calls':[],'active':{},'enabled':{}}
        case=args.case
        retained=None
        if case.startswith('retained-'):retained=case[len('retained-'):].replace('dedicated','dedicated_card')
        if case in ['publish-rollback','foreign-publish','crash-publish','running-force-refused']:retained='exclusive'
        if case=='retained-concurrent':state['phys']['0']=phy(['managed','AP'],None);state['create_failure']=True
        if case in ['no-combinations','private-secrets']:state['phys']['0']=phy(['managed','AP'],None)
        if case=='split-combinations':state['phys']['0']=phy(['managed','AP'],'\t\t* #{ managed } <= 1, total <= 1, #channels <= 1\n\t\t* #{ AP } <= 1, total <= 1, #channels <= 1')
        if case=='shared-one-slot':state['phys']['0']=phy(['managed','AP'],'\t\t* #{ managed, AP } <= 1, total <= 2, #channels <= 1')
        if case=='ap-vlan-only':state['phys']['0']=phy(['managed','AP'],'\t\t* #{ managed } <= 1, #{ AP/VLAN } <= 1, total <= 2, #channels <= 1')
        if case in ['no-combinations','split-combinations','shared-one-slot','ap-vlan-only','fresh-concurrent','private-secrets']:
            del state['interfaces']['wlan9'];del state['phys']['9']
        if case=='fresh-dedicated':state['phys']['0']=phy(['managed'],None)
        if case=='retained-dedicated':state['phys']['0']=phy(['managed'],None)
        if case in ['setup-failed','hostapd-failed','dnsmasq-failed']:
            unit={'setup-failed':'ap-setup','hostapd-failed':'hostapd','dnsmasq-failed':'dnsmasq'}[case]
            state['fail_unit']='ng-gateway-'+unit+'.service'
        if case=='stale-auto':state['enabled']['ng-gateway-ap-auto.service']=True
        if case=='legacy-exclusive':retained='exclusive'
        if case=='same-phy-dedicated':retained='dedicated_card';state['interfaces']['wlan9']['phy']=0
        if case in ['retained-interface-drift','owner-generation-mismatch','owner-pending']:retained='concurrent'
        if case=='no-wireless':state['interfaces']={};state['phys']={}
        if case=='no-ap-role':
            state['interfaces']={'wlan0':state['interfaces']['wlan0']};state['phys']={'0':phy(['managed','AP/VLAN'],None)}
        if case=='shared-two-slot':state['phys']['0']=phy(['managed','AP'],'\t\t* #{ managed, AP } <= 2, total <= 2, #channels <= 1')
        if case=='multiline-combinations':state['phys']['0']=phy(['managed','AP'],'\t\t* #{ managed } <= 1, #{ AP } <= 1,\n\t\t  total <= 2, #channels <= 1')
        if case=='large-phy':state['phys']['0']+='x'*(1048576+32)
        if case=='native-phy-timeout':state['phy_timeout']=True
        if case=='intent-stat-failed':state['intent_stat_failure']=True
        if case=='degraded-owner':retained='exclusive';state['interfaces']['wlan0']['type']='AP'
        if case=='active-retained-owner':
            retained='exclusive';state['interfaces']['wlan0']['type']='AP';state['active']={name:True for name in ['ng-gateway-ap-setup.service','ng-gateway-hostapd.service','ng-gateway-dnsmasq.service']}
        if case=='cleanup-failed':state['fail_unit']='ng-gateway-hostapd.service';state['delete_failure']=True
        if case in ['publish-rollback','foreign-publish']:state['publication_failure']=True
        if case=='foreign-publish':state['replace_published']=True
        if case=='crash-publish':state['crash_after_first_publish']=True
        for iface,v in state['interfaces'].items():
            path=Path('/sys/class/net')/iface;(path/'phy80211').mkdir(parents=True);(path/'wireless').mkdir()
            (path/'phy80211/name').write_text('phy'+str(v['phy'])+'\n');(path/'address').write_text(v['mac']+'\n')
        units=Path('/opt/ng-gateway/systemd');units.mkdir(parents=True)
        for unit in ['ng-gateway-ap-setup.service','ng-gateway-ap-auto.service','ng-gateway-hostapd.service','ng-gateway-dnsmasq.service']:shutil.copy2(Path(args.units)/unit,units/unit)
        etc=Path('/var/lib/ng-gateway/ap');etc.mkdir(parents=True)
        files=config(retained) if retained else {}
        if case in ['invalid-mode','invalid-identity','malformed-env','oversized-env','partial-retained','pending-intent']:
            files=config('concurrent')
        if case=='legacy-exclusive':files['ap-env']=files['ap-env'].replace('AP_MODE="exclusive"\n','').replace('AP_EXCLUSIVE="true"','AP_EXCLUSIVE=TrUe')
        if case=='retained-interface-drift':files['dnsmasq-ap.conf']=files['dnsmasq-ap.conf'].replace('interface=wlan0_ap','interface=wlan9')
        if case=='invalid-mode':files['ap-env']=files['ap-env'].replace('AP_MODE="concurrent"','AP_MODE="invalid"')
        if case=='invalid-identity':files['ap-env']=files['ap-env'].replace('wlan0_ap','$(touch /etc/unexpected-execution)')
        if case=='malformed-env':files['ap-env']+='AP_MODE="unterminated\n'
        if case=='oversized-env':files['ap-env']+='#'+('x'*70000)+'\n'
        if case=='partial-retained':del files['hostapd.conf']
        for name,text in files.items():(etc/name).write_text(text);(etc/name).chmod(0o600)
        before={name:{'text':(etc/name).read_text(),'inode':(etc/name).lstat().st_ino} for name in files}
        if case=='pending-intent':(etc/'.ap-config.intent').write_text('OTHER-UNRESOLVED\n')
        if case in ['foreign-NM-rule','symlink-NM-rule']:
            nm=Path('/etc/NetworkManager/conf.d');nm.mkdir(parents=True)
            if case=='foreign-NM-rule':(nm/'90-ng-gateway-ap-unmanaged.conf').write_text('FOREIGN-POLICY=preserve\n')
            else:
                Path('/etc/foreign-policy').write_text('FOREIGN-POLICY=preserve\n');(nm/'90-ng-gateway-ap-unmanaged.conf').symlink_to('/etc/foreign-policy')
        if case in ['active-retained-owner','owner-generation-mismatch','owner-pending','degraded-owner']:
            owner=Path('/run/ng-gateway-ap');owner.mkdir(mode=0o700)
            (owner/'interface-owner').write_text('NGAP01 pending concurrent wlan0_ap wlan0 0 0 pending\n' if case=='owner-pending' else 'NGAP01 owned exclusive wlan0 wlan0 0 10 0x10\n')
        if case=='running-force-refused':
            owner=Path('/run/ng-gateway-ap');owner.mkdir(mode=0o700);(owner/'interface-owner').write_text('NGAP01 owned exclusive wlan0 wlan0 0 10 0x10\n')
        binpath=directory/'bin';binpath.mkdir();peer=binpath/'native-peer';peer.write_text(PEER);peer.chmod(0o700)
        for name in ['iw','nmcli','ip','systemctl','hostapd','dnsmasq','iptables','sysctl','sleep','mv','stat']:(binpath/name).symlink_to(peer)
        statepath=directory/'state.json';statepath.write_text(json.dumps(state))
        environment=dict(os.environ,PATH=str(binpath)+os.pathsep+os.environ['PATH'],NG_BOOT_TEST_STATE=str(statepath),NG_BOOT_TEST_RUNTIME=str(Path(args.runtime).resolve()),DEFER_SERVICE_ACTIVATION='0' if case in ['setup-failed','hostapd-failed','dnsmasq-failed','cleanup-failed'] else '1')
        if case in ['publish-rollback','foreign-publish','crash-publish','running-force-refused']:environment['FORCE_REGENERATE']='1'
        result=subprocess.run(['bash',str(Path(args.runtime)/'init-network.sh')],env=environment,capture_output=True,text=True,timeout=35)
        after=json.loads(statepath.read_text());names=['ap-env','hostapd.conf','dnsmasq-ap.conf']
        stage_records={}
        for stage in etc.glob('.ap-bootstrap.*'):
            stage_records[stage.name]={}
            for entry in names+['old-'+name for name in names]:
                item=stage/entry
                if item.exists() or item.is_symlink():stage_records[stage.name][entry]={'inode':item.lstat().st_ino,'sha256':hashlib.sha256(item.read_bytes()).hexdigest()}
        row={'temporary_root':str(directory),'stage_records':stage_records,'case':case,'exit_code':result.returncode,'stdout':result.stdout,'stderr':result.stderr,'calls':after['calls'],'enabled':after['enabled'],'active':after['active'],
             'files':{name:{'text':(etc/name).read_text(),'inode':(etc/name).lstat().st_ino,'mode':(etc/name).stat().st_mode&0o777} for name in names if (etc/name).exists()},
             'intent_exists':(etc/'.ap-config.intent').exists(),'namespace':{'network':os.readlink('/proc/self/ns/net'),'mount':os.readlink('/proc/self/ns/mnt')},'real_interfaces':['lo']}
        try:
            failed=case in ['invalid-mode','invalid-identity','malformed-env','oversized-env','partial-retained','setup-failed','hostapd-failed','dnsmasq-failed','publish-rollback','foreign-publish','crash-publish','pending-intent','running-force-refused','same-phy-dedicated','retained-interface-drift','large-phy','native-phy-timeout','intent-stat-failed','foreign-NM-rule','symlink-NM-rule','owner-generation-mismatch','owner-pending','cleanup-failed','degraded-owner']
            assert (result.returncode!=0)==failed,('unexpected exit',case,result.returncode)
            assert not Path('/etc/unexpected-execution').exists()
            assert 'command not found' not in result.stderr and 'unbound variable' not in result.stderr,result.stderr
            first_start=next((i for i,c in enumerate(after['calls']) if c['tool']=='systemctl' and c['argv'][0] in ['start','restart']),len(after['calls']))
            assert not any(c['tool']=='iw' and 'interface' in c['argv'] and 'add' in c['argv'] for c in after['calls'][:first_start]), 'bootstrap capability detection must not create an interface'
            effects=[c for c in after['calls'] if c['tool']=='systemctl' and c['argv'][0] in ['enable','disable','start','restart','stop','daemon-reload']]
            if case in ['invalid-mode','invalid-identity','malformed-env','oversized-env','partial-retained','pending-intent','running-force-refused','same-phy-dedicated','retained-interface-drift','large-phy','native-phy-timeout','owner-generation-mismatch','owner-pending','degraded-owner']:
                assert effects==[],effects
                assert all((etc/name).read_text()==v['text'] and (etc/name).lstat().st_ino==v['inode'] for name,v in before.items())
            elif case in ['publish-rollback','foreign-publish','crash-publish']:
                assert effects==[]
                if case=='publish-rollback':
                    assert all((etc/name).read_text()==v['text'] and (etc/name).lstat().st_ino==v['inode'] for name,v in before.items())
                    assert not row['intent_exists']
                else:
                    assert row['intent_exists']
                    assert any(records.get('old-ap-env',{}).get('inode')==before['ap-env']['inode'] and records.get('old-ap-env',{}).get('sha256')==hashlib.sha256(before['ap-env']['text'].encode()).hexdigest() for records in stage_records.values()),stage_records
                    if case=='foreign-publish':assert (etc/'ap-env').read_text()=='FOREIGN=preserve\n'
                retry=subprocess.run(['bash',str(Path(args.runtime)/'init-network.sh')],env=environment,capture_output=True,text=True,timeout=15) if case!='publish-rollback' else None
                if retry:assert retry.returncode!=0
            elif case in ['foreign-NM-rule','symlink-NM-rule']:
                assert effects==[]
                assert Path('/etc/NetworkManager/conf.d/90-ng-gateway-ap-unmanaged.conf').read_text()=='FOREIGN-POLICY=preserve\n'
                if case=='symlink-NM-rule':assert Path('/etc/foreign-policy').read_text()=='FOREIGN-POLICY=preserve\n'
            elif case=='intent-stat-failed':
                assert effects==[] and row['intent_exists']
                stages=list(etc.glob('.ap-bootstrap.*'));assert len(stages)==1
                assert all((stages[0]/name).exists() for name in names)
            elif case in ['no-wireless','no-ap-role']:
                assert effects==[] and row['files']=={}
            elif failed:
                starts=[c['argv'][-1] for c in after['calls'] if c['tool']=='systemctl' and c['argv'][0] in ['start','restart']]
                if case=='setup-failed':assert starts==['ng-gateway-ap-setup.service'],starts
                assert Path('/run/ng-gateway-ap/interface-owner').exists()==(case=='cleanup-failed')
            else:
                mode=retained or ('concurrent' if case in ['fresh-concurrent','stale-auto','shared-two-slot','multiline-combinations'] else 'dedicated_card' if case=='fresh-dedicated' else 'exclusive')
                enabled=after['enabled'];physical=mode=='exclusive'
                assert enabled.get('ng-gateway-ap-auto.service')==physical,enabled
                assert all(enabled.get('ng-gateway-'+unit+'.service')==(not physical) for unit in ['ap-setup','hostapd','dnsmasq']),enabled
                if case=='active-retained-owner':assert not any(c['tool']=='systemctl' and c['argv'][0] in ['start','restart','stop'] for c in after['calls'])
                if retained:assert all((etc/name).read_text()==v['text'] and (etc/name).lstat().st_ino==v['inode'] for name,v in before.items())
                else:
                    assert 'AP_MODE="'+mode+'"' in (etc/'ap-env').read_text()
                    assert all((etc/name).stat().st_mode&0o777==0o600 for name in names)
                    hostapd=(etc/'hostapd.conf').read_text().splitlines()
                    assert 'ap_isolate=1' in hostapd
                    prefix='wpa_passphrase='
                    password=next(line[len(prefix):] for line in hostapd if line.startswith(prefix))
                    assert len(password)==48 and all(c in '0123456789abcdef' for c in password)
                    assert password not in result.stdout and password not in result.stderr
                nm=Path('/etc/NetworkManager/conf.d/90-ng-gateway-ap-unmanaged.conf')
                assert nm.exists()==(mode=='concurrent')
                if nm.exists():assert 'interface-name:=wlan0_ap;' in nm.read_text()
            assert 'Password:' not in result.stdout
            row['state']='PASS'
        except BaseException as error:
            row.update(state='FAILED',failure={'type':type(error).__name__,'message':str(error),'traceback':traceback.format_exc()})
        print('NG_AP_BOOT_CASE:'+json.dumps(row,ensure_ascii=False))
        return int(row['state']!='PASS')


def main():
    """The outer observer proves namespace isolation and waits for every test process."""
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--runtime',default=str(Path(__file__).resolve().parents[1]))
    parser.add_argument('--units',default=str(Path(__file__).resolve().parents[3]/'systemd'))
    parser.add_argument('--case',choices=CASES)
    parser.add_argument('--inside',action='store_true')
    parser.add_argument('--outside-net')
    parser.add_argument('--outside-mount')
    args=parser.parse_args()
    if args.inside:return inside(args)
    assert os.geteuid()==0 and sys.platform=='linux','private namespace tests require Linux root'
    net=os.readlink('/proc/self/ns/net');mount=os.readlink('/proc/self/ns/mnt')
    interfaces=sorted(p.name for p in Path('/sys/class/net').iterdir())
    records=[]
    for case in [args.case] if args.case else CASES:
        cmd=['unshare','--mount','--net','--pid','--fork','--mount-proc',sys.executable,str(Path(__file__).resolve()),'--inside','--case',case,'--runtime',args.runtime,'--units',args.units,'--outside-net',net,'--outside-mount',mount]
        answer=subprocess.run(cmd,capture_output=True,text=True,timeout=65)
        prefix='NG_AP_BOOT_CASE:'
        values=[line[len(prefix):] for line in answer.stdout.splitlines() if line.startswith(prefix)]
        assert len(values)==1,(case,answer.returncode,answer.stdout[-3000:],answer.stderr[-3000:])
        row=json.loads(values[0]);assert not Path(row['temporary_root']).exists(),row['temporary_root'];row['namespace_process_exit_code']=answer.returncode;row['namespace_stderr']=answer.stderr;records.append(row)
    assert os.readlink('/proc/self/ns/net')==net and os.readlink('/proc/self/ns/mnt')==mount
    assert sorted(p.name for p in Path('/sys/class/net').iterdir())==interfaces
    print(json.dumps({'state':'AP_BOOTSTRAP_PRIVATE_NAMESPACE_SOFTWARE_PASS' if all(row['state']=='PASS' for row in records) else 'AP_BOOTSTRAP_PRIVATE_NAMESPACE_SOFTWARE_FAILURE_PRESERVED','cases':len(records),'outside_interfaces':interfaces,'outside_network_namespace':net,'outside_mount_namespace':mount,'results':records,'real_user_radio_or_service_actions':False,'formal_acceptance':False},ensure_ascii=False,indent=2))
    return int(any(row['state']!='PASS' for row in records))

if __name__=='__main__':raise SystemExit(main())
