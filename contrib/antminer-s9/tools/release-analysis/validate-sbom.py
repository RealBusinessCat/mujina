#!/usr/bin/env python3
# Numbers 6:24-26 (KJV)
# The LORD bless thee, and keep thee:
# The LORD make his face shine upon thee, and be gracious unto thee:
# The LORD lift up his countenance upon thee, and give thee peace.
#
# Validate both SBOMs against the CycloneDX 1.6 schema bundled with cyclonedx-python-lib.
# Install that library in a separate environment before running this script.
from pathlib import Path
import json, re
from importlib.metadata import version
from cyclonedx.schema import SchemaVersion
from cyclonedx.validation.json import JsonStrictValidator

D=Path(__file__).resolve().parent.parent
data=(D/'bom.json').read_bytes()
assert data==(D/'publish/bom.json').read_bytes(),'SBOM copies differ'
bom=json.loads(data)
assert bom['specVersion']=='1.6'
validator=JsonStrictValidator(SchemaVersion.V1_6)
error=validator.validate_str(data.decode())
if error:
 raise SystemExit(str(error))

components=bom['components']
refs=[bom['metadata']['component']['bom-ref']]+[c['bom-ref'] for c in components]
assert len(refs)==len(set(refs)),'Duplicate component references'
graph={}
for d in bom['dependencies']:
 assert d['ref'] in refs and d['ref'] not in graph,'Invalid dependency entry'
 assert all(t in refs for t in d.get('dependsOn',[])),'Unknown dependency target'
 graph[d['ref']]=d.get('dependsOn',[])
assert set(graph)==set(refs),'Missing dependency entries'

seen=set();stack=[refs[0]]
while stack:
 n=stack.pop()
 if n not in seen:
  seen.add(n);stack.extend(graph[n])
assert seen==set(refs),'Some components are unreachable'
for c in components:
 assert any(h['alg']=='SHA-256' and re.fullmatch('[0-9a-f]{64}',h['content'])
            for h in c.get('hashes',[])), 'Missing SHA-256: '+c['name']

print('Valid CycloneDX 1.6 SBOM; cyclonedx-python-lib',version('cyclonedx-python-lib'))
print(f'{len(components)} components, all with SHA-256; {len(graph)} dependency entries; '
      f'{sum(map(len,graph.values()))} dependency edges; all components reachable')
