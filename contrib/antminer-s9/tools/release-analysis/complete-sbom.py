#!/usr/bin/env python3
# Numbers 6:24-26 (KJV)
# The LORD bless thee, and keep thee:
# The LORD make his face shine upon thee, and be gracious unto thee:
# The LORD lift up his countenance upon thee, and give thee peace.
#
# Add missing hashes and a dependency graph to the release SBOM.
# Run from the release folder with a read-only extraction of the SD root filesystem:
#   python3 tools/complete-sbom.py --image-root ROOT [--packages OPENWRT_BIN]
# The disk images and other release inputs are never written.
from pathlib import Path
import argparse, collections, hashlib, json, os, re, shutil, stat, tarfile, tomllib
from datetime import datetime, timezone

os.umask(0o077)
D=Path(__file__).resolve().parent.parent
ap=argparse.ArgumentParser()
ap.add_argument('--image-root',type=Path,required=True)
ap.add_argument('--packages',type=Path,help='OpenWrt bin directory containing built .apk archives')
a=ap.parse_args()
FS=a.image_root.resolve()

def sha(data):
 return hashlib.sha256(data).hexdigest()

def file_sha(p):
 h=hashlib.sha256()
 with p.open('rb') as f:
  for block in iter(lambda:f.read(1024*1024),b''):
   h.update(block)
 return h.hexdigest()

bom=json.loads((D/'bom.json').read_text())
components=bom['components']
root=bom['metadata']['component']
by_name={c['name']:c for c in components if not c.get('purl','').startswith('pkg:cargo/')}

def prop(c,name):
 return next((p['value'] for p in c.get('properties',[]) if p['name']=='mujina:'+name),None)

def setprop(c,name,value):
 ps=[p for p in c.get('properties',[]) if p['name']!='mujina:'+name]
 ps.append({'name':'mujina:'+name,'value':str(value)})
 c['properties']=ps

assert file_sha(D/'mujina-s9-release-20261229.img')==root['hashes'][0]['content']

def image_file(rel):
 p=FS/rel.lstrip('/')
 # Do not follow a parent symlink outside the extracted filesystem.
 parent=p.parent.resolve()
 if parent!=FS and FS not in parent.parents:
  raise SystemExit('Image path leaves the extracted filesystem: /'+rel)
 return p

# Read package ownership and dependencies from the database inside the image.
packages={}
for block in (FS/'lib/apk/db/installed').read_text().split('\n\n'):
 f={}; files=[]; directory=''
 for line in block.splitlines():
  if len(line)<2 or line[1]!=':':continue
  key,value=line[0],line[2:]
  if key=='F':directory=value
  elif key=='R':files.append((directory+'/'+value).lstrip('/'))
  elif key in ('P','V','D','p'):f[key]=value
 if 'P' in f:
  f['files']=files
  packages[f['P']]=f

apk={c['name']:c for c in components if c.get('purl','').startswith('pkg:apk/')}
assert set(apk)==set(packages),'SBOM and image package lists differ'
for name,c in apk.items():
 assert c['version']==packages[name]['V'],'Package version differs: '+name

def record(c,digest,source):
 existing=[h for h in c.get('hashes',[]) if h['alg']=='SHA-256']
 if existing and existing[0]['content']!=digest:
  raise SystemExit('Existing hash differs for '+c['name'])
 if not existing:
  c.setdefault('hashes',[]).append({'alg':'SHA-256','content':digest})
 setprop(c,'hash_source',source)

archives=collections.defaultdict(list)
if a.packages:
 for p in a.packages.rglob('*.apk'):
  archives[p.name].append(p)

for name,c in sorted(apk.items()):
 # A multi-file package is hashed as a sorted manifest of its installed files.
 # Each UTF-8 line is: /image/path TAB file|symlink TAB SHA-256 of contents or link target.
 lines=[]
 for rel in sorted(packages[name]['files']):
  p=image_file(rel)
  mode=p.lstat().st_mode
  if stat.S_ISLNK(mode):
   kind,digest='symlink',sha(os.fsencode(os.readlink(p)))
  elif stat.S_ISREG(mode):
   kind,digest='file',file_sha(p)
  else:
   raise SystemExit('Unsupported image file type: /'+rel)
  lines.append(f'/{rel}\t{kind}\t{digest}\n')
 manifest=''.join(lines).encode()
 record(c,sha(manifest),'SHA-256 of sorted manifest of files installed in the SD image')
 setprop(c,'hash_manifest_files',len(lines))
 setprop(c,'hash_manifest_format','Sorted UTF-8 lines: /path<TAB>file|symlink<TAB>SHA-256 of file bytes or symlink target<LF>')
 archive_name=f"{name}-{c['version']}.apk"
 found={file_sha(p) for p in archives.get(archive_name,[])}
 if prop(c,'incremental_rebuild'):
  # Cached OpenWrt package archives do not contain the incremental changes.
  c['properties']=[p for p in c.get('properties',[]) if p['name'] not in
                   ('mujina:build_apk_archive','mujina:build_apk_sha256')]
 elif len(found)==1:
  setprop(c,'build_apk_archive',archive_name)
  setprop(c,'build_apk_sha256',next(iter(found)))

miner=by_name['mujina-miner']
record(miner,file_sha(image_file('usr/bin/mujina-minerd')),'Miner binary in the SD image: /usr/bin/mujina-minerd')
setprop(miner,'path','/usr/bin/mujina-minerd')
miner_source=D/('mujina-miner-'+prop(root,'miner_commit')[:7]+'-source.tar.gz')
setprop(miner,'source_archive',miner_source.name)
setprop(miner,'source_archive_sha256',file_sha(miner_source))

modules={c['name'].replace('-','_'):c for c in components
         if any(p['name']=='syft:package:type' and p['value']=='linux-kernel-module'
                for p in c.get('properties',[]))}
module_files={}
for name,c in modules.items():
 rel=f"lib/modules/{by_name['linux-kernel']['version']}/{name.replace('_','-') if name=='usb_storage' else name}.ko"
 p=image_file(rel)
 record(c,file_sha(p),'Kernel module in the SD image: /'+rel)
 setprop(c,'path','/'+rel)
 module_files[name]=p

openwrt_source=D/'openwrt-b46cd5b9d451-source.tar.gz'
record(by_name['openwrt'],file_sha(openwrt_source),'Source archive: '+openwrt_source.name)

assert all(any(h['alg']=='SHA-256' for h in c.get('hashes',[])) for c in components)

graph={c['bom-ref']:set() for c in [root]+components}
def ref(c):
 return by_name[c]['bom-ref'] if isinstance(c,str) else c['bom-ref']
def edge(source,target):
 s=source if source==root['bom-ref'] else ref(source)
 t=ref(target)
 if s!=t:graph[s].add(t)

# Cargo.lock contains normal, build, development and other-platform dependencies.
with tarfile.open(miner_source) as archive:
 members=[m for m in archive.getmembers() if m.name.count('/')==1 and m.name.endswith('/Cargo.lock')]
 assert len(members)==1
 lock_bytes=archive.extractfile(members[0]).read()
lock=tomllib.loads(lock_bytes.decode())['package']
crates={(c['name'],c['version']):c for c in components
        if c.get('purl','').startswith('pkg:cargo/') or c['name']=='mujina-miner'}
assert set(crates)=={(p['name'],p['version']) for p in lock}

for p in lock:
 c=crates[(p['name'],p['version'])]
 for dep in p.get('dependencies',[]):
  parts=dep.split()
  candidates=[q for q in lock if q['name']==parts[0]
              and (len(parts)<2 or q['version']==parts[1])
              and (len(parts)<3 or q.get('source')==' '.join(parts[2:]).strip('()'))]
  assert len(candidates)==1,f'Cannot resolve {p["name"]} dependency {dep}'
  q=candidates[0]
  edge(c,crates[(q['name'],q['version'])])
setprop(miner,'cargo_lock_sha256',sha(lock_bytes))

# Resolve OpenWrt dependencies by package name, then by provided virtual name.
providers=collections.defaultdict(set)
provided_by=collections.defaultdict(set)
for name,p in packages.items():
 providers[name].add(name)
 for offered in p.get('p','').split():
  provided_by[re.split(r'[<>=~]',offered,maxsplit=1)[0]].add(name)
for name,p in packages.items():
 for dep in p.get('D','').split():
  if dep.startswith('!'):continue  # Conflicts are not dependencies.
  n=re.split(r'[<>=~]',dep,maxsplit=1)[0]
  matches=providers.get(n) or provided_by.get(n)
  assert matches and len(matches)==1,f'Cannot resolve {name} dependency {dep}'
  target=next(iter(matches))
  edge(apk[name],apk[target])
 setprop(apk[name],'package_depends',p.get('D',''))

# Modules depend on the kernel and on the modules listed in their own metadata.
kernel=by_name['linux-kernel']
edge(apk['kernel'],kernel)
for name,c in modules.items():
 edge(c,kernel)
 owners=[n for n,p in packages.items() if prop(c,'path').lstrip('/') in p['files']]
 for owner in owners:
  edge(apk[owner],c)
 data=module_files[name].read_bytes()
 deps=re.findall(rb'(?:^|\x00)depends=([A-Za-z0-9_,-]*)\x00',data)
 assert len(deps)==1,'Cannot read module dependencies: '+name
 for dep in deps[0].decode().split(','):
  if dep:edge(c,modules[dep.replace('-','_')])

# Services and scripts supplied by the image recipe.
edge('mujina-s9-guard','mujina-miner')
edge('mujina-minerd-init','mujina-s9-guard')
edge('mujina-minerd-init','procd')
edge('mujina-minerd-init','busybox')
edge('mujina-bootlog','procd')
edge('mujina-bootlog','busybox')
for script in ('install-nand.sh','pin-mac.sh'):
 edge(script,'busybox')
for tool in ('static-nandwrite','static-flash_erase','static-ubiattach'):
 edge('install-nand.sh',tool)
edge('mujina-miner','linux-kernel')

# Put platform components and recipe-installed applications directly under the release.
top=root['bom-ref']
for c in components:
 if c['bom-ref'].startswith('mujina:') and not c['name'].startswith('static-'):
  edge(top,c)
edge(top,miner)
edge(top,'openwrt')

def reachable():
 seen=set();stack=[top]
 while stack:
  n=stack.pop()
  if n not in seen:
   seen.add(n);stack.extend(graph[n]-seen)
 return seen

# OpenWrt contains the installed package set. Link it to packages that are not
# prerequisites of another package, then expose any remaining cyclic groups.
owrt=by_name['openwrt']
required={t for c in apk.values() for t in graph[c['bom-ref']]}
for name,c in sorted(apk.items()):
 if c['bom-ref'] not in required:
  edge(owrt,c)
for name,c in sorted(apk.items()):
 if c['bom-ref'] not in reachable():
  edge(owrt,c)

# Keep any lock-only crates visible rather than dropping them from the graph.
for p in lock:
 c=crates[(p['name'],p['version'])]
 if c['bom-ref'] not in reachable():
  edge(top,c)
  setprop(c,'dependency_note','Listed in Cargo.lock but not reachable from the miner dependencies')
for c in components:
 if c['bom-ref'] not in reachable():
  edge(top,c)

bom['dependencies']=[{'ref':r,'dependsOn':sorted(graph[r])} for r in sorted(graph)]
setprop(root,'dependency_sources','Cargo.lock; installed OpenWrt APK database (D and p fields); kernel module metadata; image recipe startup files')
bom['version']=bom.get('version',1)+1
bom['metadata']['timestamp']=datetime.now(timezone.utc).replace(microsecond=0).isoformat()

text=json.dumps(bom,indent=2)+'\n'
assert '/workspace/' not in text and '/tmp/' not in text and '/home/' not in text
(D/'bom.json').write_text(text)
shutil.copyfile(D/'bom.json',D/'publish/bom.json')
print('components',len(components))
print('dependency entries',len(bom['dependencies']),'edges',sum(len(v) for v in graph.values()))
print('top-level components',len(graph[top]))
print('OpenWrt packages with recorded APK archive hashes',
      sum(prop(c,'build_apk_sha256') is not None for c in apk.values()),'of',len(apk))
print('hash sources',dict(collections.Counter(prop(c,'hash_source') or 'existing image component hash' for c in components)))
