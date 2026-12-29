#!/usr/bin/env python3
# Triage kernel CVEs against the recorded build of the released kernel.
# Run from the release folder:
#   python3 tools/triage-kernel.py --kernel-source UPPER --kernel-source BASE
# Without --kernel-source, reuse the file evidence saved by the previous run.
from pathlib import Path, PurePosixPath
import argparse, collections, csv, hashlib, io, json, os, re

os.umask(0o077)
D=Path(__file__).resolve().parent.parent
ap=argparse.ArgumentParser()
ap.add_argument('--kernel-source',type=Path,action='append',default=[],
                help='Kernel source tree; repeat for an overlay, upper layer first')
a=ap.parse_args()

def read(p):
 return json.loads((D/p).read_text())

adv=read('tools/data/kernel-advisories.json')
build=read('tools/data/kernel-build.json')
config_path=D/'linux-6.18.67.config'
assert hashlib.sha256(config_path.read_bytes()).hexdigest()==build['config_sha256']
config={}
for line in config_path.read_text().splitlines():
 m=re.match(r'^(CONFIG_\w+)=(.*)$',line)
 if m:
  config[m[1]]=m[2]
 else:
  m=re.match(r'^# (CONFIG_\w+) is not set$',line)
  if m: config[m[1]]='n'

def find(rel):
 for root in a.kernel_source:
  p=root/rel
  if p.is_file(): return p
 return None

def options(file):
 # Return the CONFIG conditions that build this file or its parent directories.
 f=PurePosixPath(file)
 directory=f.parent
 result=[]
 targets={f.stem+'.o'}
 while True:
  rules=[]
  for name in ('Makefile','Kbuild'):
   p=find(str(directory/name))
   if p: rules.extend(p.read_text(errors='replace').replace('\\\n',' ').splitlines())
  changed=True
  while changed:
   changed=False
   for line in rules:
    m=re.match(r'^\s*([\w.-]+?)-(y|objs|m|\$\(CONFIG_\w+\))\s*[:?+]?=\s*(.*)$',line)
    if not m or m[1] in ('obj','lib','hostprogs'): continue
    if targets.intersection(m[3].split()):
     parent=m[1]+'.o'
     if parent not in targets:
      targets.add(parent); changed=True
     cfg=re.search(r'CONFIG_\w+',m[2])
     if cfg: result.append(cfg[0])
  for line in rules:
   m=re.match(r'^\s*(?:obj|lib)-(y|m|\$\(CONFIG_\w+\))\s*[:?+]?=\s*(.*)$',line)
   if m and targets.intersection(m[2].split()):
    cfg=re.search(r'CONFIG_\w+',m[1])
    if cfg: result.append(cfg[0])
  if directory==PurePosixPath('.'): break
  targets={directory.name+'/'}
  directory=directory.parent
 return list(dict.fromkeys(result))

evidence_path=D/'tools/data/kernel-file-evidence.json'
if a.kernel_source:
 evidence={}
 for file in sorted({f for v in adv.values() for f in v['files']}):
  if file in build['sources']: status='built'
  elif file in build['dependencies']: status='included'
  elif find(file) is None: status='missing from source'
  elif file.endswith(('.c','.S','.rs','.h')): status='not built'
  else: status='unknown'
  opts=options(file) if not file.endswith('.h') else []
  evidence[file]={'status':status,'objects':build['sources'].get(file,[]),
                  'config':[f'{c}={config.get(c,"absent")}' for c in opts]}
 evidence_path.write_text(json.dumps(evidence,indent=1,sort_keys=True)+'\n')
else:
 evidence=read('tools/data/kernel-file-evidence.json')

def areas(files,vectors):
 tags=set()
 for f in files:
  if f.startswith(('net/','include/net/','drivers/net/','include/linux/netfilter',
                   'include/linux/skbuff','include/linux/netdevice','include/uapi/linux/netfilter')):
   tags.add('network')
  if f.startswith(('drivers/net/wireless','net/wireless','net/mac80211')): tags.add('wifi')
  if f.startswith(('drivers/usb/','include/linux/usb')): tags.add('usb')
  if f.startswith(('drivers/mtd/','fs/ubifs/','include/linux/mtd','include/linux/ubi','include/uapi/mtd')):
   tags.add('mtd-ubifs')
  if f.startswith(('fs/fat/','fs/nls/')): tags.add('vfat')
 if any(('AV:N' in x or 'AV:A' in x) for x in vectors): tags.add('network-cvss')
 return sorted(tags)

# Later kernel versions may add or rename files. A missing file can still be
# assigned to a whole subsystem when that subsystem is disabled and none of its
# source files or headers occurs in this build.
disabled_subsystems=[
 ('drivers/net/wireless/',('CONFIG_CFG80211',)),
 ('fs/smb/',('CONFIG_CIFS','CONFIG_SMB_SERVER')),
 ('drivers/gpu/drm/',('CONFIG_DRM',)),
 ('sound/',('CONFIG_SOUND',)),
]
def disabled_subsystem(f):
 if evidence[f]['status']!='missing from source': return None
 for prefix,opts in disabled_subsystems:
  if f.startswith(prefix) and all(config.get(o,'n')=='n' for o in opts):
   if not any(x.startswith(prefix) for group in (build['sources'],build['dependencies']) for x in group):
    return ', '.join(o+'=n' for o in opts)
 return None

rows=[]
for ident,v in sorted(adv.items()):
 files=v['files']
 present=[f for f in files if evidence[f]['status'] in ('built','included')]
 uncertain=[f for f in files if evidence[f]['status'] not in ('built','included','not built')
            and not f.startswith('Documentation/')]
 other_arch=lambda f: f.startswith('arch/') and not f.startswith('arch/arm/')
 uncertain=[f for f in uncertain if not other_arch(f)]
 resolved=[f for f in uncertain if disabled_subsystem(f)]
 uncertain=[f for f in uncertain if f not in resolved and not (resolved and f.startswith('tools/testing/'))]
 if present:
  category='Open risk'
  reason='Affected code is linked into the kernel or included by linked code; needs review.'
 elif uncertain or not files:
  category='Open risk'
  reason='Affected files could not be mapped to this kernel build; needs review.'
 elif all(other_arch(f) for f in files):
  category='Not applicable'
  reason='Only other CPU architectures are affected; this kernel is ARM.'
 else:
  category='Not applicable'
  reason='No affected file is linked into the kernel or shipped modules, or included by linked code.'
 if category=='Not applicable' and resolved:
  reason='Affected files belong to a disabled subsystem with no linked code: '+ '; '.join(sorted({disabled_subsystem(f) for f in resolved}))+'.'
 tags=areas(files,v['cvss'])
 unfixed=not v['later_6_18_fixes']
 priority='1' if category=='Open risk' and (unfixed or tags) else ('2' if category=='Open risk' else '3')
 details=[]
 for f in files:
  e=evidence[f]
  cfg=(' ['+', '.join(e['config'])+']') if e['config'] else ''
  obj=(' -> '+', '.join(e['objects'])) if e['objects'] else ''
  details.append(f+' ('+e['status']+')'+obj+cfg)
 rows.append({'cve':ident,'category':category,'priority':priority,
  'later_6_18_fixes':', '.join(v['later_6_18_fixes']) or 'Not listed',
  'exposure':', '.join(tags),'description':v['summary'].replace('\n',' '),
  'reason':reason,'files_and_build_evidence':'; '.join(details),'cvss':' '.join(v['cvss'])})

buf=io.StringIO(newline='')
writer=csv.DictWriter(buf,fieldnames=list(rows[0]),lineterminator='\n')
writer.writeheader(); writer.writerows(rows)
(D/'CVE-KERNEL.csv').write_text(buf.getvalue())

def esc(s): return str(s).replace('|','/').replace('\n',' ')
counts=collections.Counter(r['category'] for r in rows)
lines=['# Release 2026-12-29: Linux 6.18.67 kernel CVE matches','',
 'Source: OSV Linux advisory database, downloaded 2026-12-29, and the Linux CNA records.',
 'See CVE-REPORT.md for the method. CVE-KERNEL.csv contains detailed file, object and CONFIG evidence.',
 'Priority 1: open risk with no later 6.18 fix listed, or with network, wireless, USB or storage exposure.',
 'Priority 2: other open risks. Priority 3: not applicable.','',
 'Disabled kernel features: Multipath TCP, IPv4 and IPv6 multicast routing, IPsec/XFRM (already disabled previously) and USB. USB sticks do not work with this image.',
 'Dropbear starts with -j and -k on SD and NAND boots in normal and failsafe mode; password login is unchanged.','',
 f'Total: {len(rows)}. '+'. '.join(f'{k}: {counts[k]}' for k in ('Not applicable','Mitigated','Open risk'))+'.','',
 '| CVE | Description | Later 6.18 fixes | Triage | Priority | Exposure |',
 '|---|---|---|---|---|---|']
for r in rows:
 cat=r['category']
 if cat=='Open risk':
  cat='Open risk: mapping unknown' if r['reason'].startswith('Affected files could not') else 'Open risk: review'
 lines.append('| '+' | '.join(esc(x) for x in (
  r['cve'],r['description'],r['later_6_18_fixes'],cat,r['priority'],r['exposure'] or '-'))+' |')
(D/'CVE-KERNEL.md').write_text('\n'.join(lines)+'\n')

print('total',len(rows),dict(counts))
subsets=[('no later 6.18 fix',[r for r in rows if r['later_6_18_fixes']=='Not listed'])]
subsets += [(t,[r for r in rows if t in r['exposure'].split(', ')])
            for t in ('network','network-cvss','wifi','usb','mtd-ubifs','vfat')]
for title,subset in subsets:
 print(title,len(subset),dict(collections.Counter(r['category'] for r in subset)))
print('unknown',sum(r['reason'].startswith('Affected files could not') for r in rows))
