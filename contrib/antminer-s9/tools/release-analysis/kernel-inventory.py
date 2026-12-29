#!/usr/bin/env python3
# Record the source files linked into the shipped kernel and its shipped modules.
# Usage: kernel-inventory.py OUTPUT UPPER_BUILD BASE_BUILD IMAGE_ROOT
from pathlib import Path
import argparse, hashlib, json, os, posixpath, re

ap=argparse.ArgumentParser()
ap.add_argument('output',type=Path)
ap.add_argument('upper',type=Path)
ap.add_argument('base',type=Path)
ap.add_argument('image_root',type=Path)
ap.add_argument('--middle',type=Path,action='append',default=[],
                help='Intermediate overlay layer between UPPER_BUILD and BASE_BUILD; repeat if needed')
ap.add_argument('--kernel-image',type=Path,help='Released compressed kernel, recorded by hash')
a=ap.parse_args()
os.umask(0o077)

def locate(rel):
    for root in (a.upper,*a.middle,a.base):
        p=root/rel
        if p.exists():
            return p
    return None

def sha(p):
    return hashlib.sha256(p.read_bytes()).hexdigest()

visited=set()
sources={}
headers={}

def walk(rel):
    rel=posixpath.normpath(rel)
    if rel in visited:
        return
    visited.add(rel)
    p=Path(rel)
    record=locate(str(p.parent/('.'+p.name+'.cmd')))
    if record is None:
        raise SystemExit('No build record for '+rel)
    lines=record.read_text(errors='replace').splitlines()
    command=lines[0]
    source=next((m.group(1) for l in lines if (m:=re.match(r'^source_[^ ]+ := (.+)$',l))),None)
    if source:
        sources.setdefault(source,set()).add(rel)
        # Compiler dependencies show which headers and included source files are used.
        active=False
        for line in lines:
            if line.startswith('deps_'):
                active=True
                continue
            if not active:
                continue
            dep=line.strip().rstrip('\\').strip()
            if not dep:
                if not line.strip():
                    break
                continue
            if dep.startswith('$(wildcard'):
                continue
            dep=posixpath.normpath(dep[2:] if dep.startswith('./') else dep)
            if dep.startswith('/'):
                continue
            headers.setdefault(dep,set()).add(rel)
        return

    archive=re.search(r'printf\s+"([^"]*)"\s+(.*?)\s*\|\s*xargs',command)
    if archive:
        prefix=archive.group(1).replace('%s ','').strip()
        for item in archive.group(2).split():
            walk(prefix+item)
        return

    rest=command.split(':=',1)[1]
    # Follow ordinary archive and link commands.
    if re.search(r'-ar\s',rest) or re.search(r'\s-r\s',rest):
        # Remove the leading "rm -f target;" and the archive or output target.
        if ';' in rest:
            rest=rest.split(';',1)[1]
        rest=re.sub(r'\s-o\s+\S+',' ',rest)
        for token in rest.split():
            if token.startswith('@'):
                mod=locate(token[1:])
                if mod is None:
                    raise SystemExit('Missing module list '+token)
                for item in mod.read_text().split():
                    walk(item)
            elif token.endswith(('.o','.a')) and token!=rel:
                walk(token)
        return
    raise SystemExit('Unrecognized build record for '+rel)

for start in ('built-in.a','arch/arm/lib/lib.a','lib/lib.a'):
    walk(start)

shipped=sorted((a.image_root/'lib/modules').glob('*/*.ko'))
modules=locate('modules.order').read_text().split()
for module in modules:
    name=Path(module).name.replace('.o','.ko')
    if any(p.name==name for p in shipped):
        walk(module[:-2]+'.ko')
assert len(shipped)==sum(1 for m in modules if any(p.name==Path(m).name.replace('.o','.ko') for p in shipped))

# Include additional compiled targets such as the ARM vDSO, conservatively.
for root in (a.upper,*a.middle):
    for record in sorted((root/'arch/arm/vdso').glob('.*.o.cmd')):
        name=record.name[1:-4]
        walk(str(record.parent.relative_to(root)/name))
walk('init/version-timestamp.o')

# Map generated architecture wrappers back to generic headers where applicable.
for alias,target in (
    ('arch/arm/include/generated/uapi/asm/','include/uapi/asm-generic/'),
    ('arch/arm/include/generated/asm/','include/asm-generic/'),
):
    for h in list(headers):
        if h.startswith(alias):
            generic=target+h[len(alias):]
            if locate(generic):
                headers.setdefault(generic,set()).update(headers[h])

config=locate('.config')
out={
 'kernel_version':'6.18.67',
 'kernel_sha256':sha(a.kernel_image) if a.kernel_image else None,
 'config_sha256':sha(config),
 'compiled_objects':sum(len(v) for v in sources.values()),
 'shipped_modules':[p.name for p in shipped],
 'sources':{k:sorted(v) for k,v in sorted(sources.items())},
 'dependencies':{k:len(v) for k,v in sorted(headers.items())},
}
a.output.write_text(json.dumps(out,indent=1,sort_keys=True)+'\n')
print('source files',len(sources),'dependencies',len(headers),'modules',len(shipped))
