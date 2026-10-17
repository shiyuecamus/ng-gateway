#!/usr/bin/env python3
"""Build owned scalar-format references from verified pinned upstream source."""
import argparse
import hashlib
import io
import json
from pathlib import Path
import subprocess
import tarfile


def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--source', type=Path, required=True)
    parser.add_argument('--output', type=Path, required=True)
    args = parser.parse_args()
    fixture = Path(__file__).resolve().parent
    spec = json.loads((fixture / 'qualification.json').read_text())
    source = args.source.resolve()
    commit = subprocess.check_output(['git', '-C', str(source), 'rev-parse', 'HEAD'], text=True).strip()
    if commit != spec['commit']:
        raise RuntimeError('Reference source is not the pinned commit')
    if subprocess.check_output(['git', '-C', str(source), 'status', '--porcelain', '--untracked-files=no'], text=True).strip():
        raise RuntimeError('Original tracked reference source must be clean')
    for name, digest in spec['original_files'].items():
        if sha(source / name) != digest:
            raise RuntimeError('Original source hash mismatch: ' + name)
    for name, digest in spec['patches'].items():
        if sha(fixture / name) != digest:
            raise RuntimeError('Qualification patch hash mismatch: ' + name)
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=False)
    archive = subprocess.check_output(['git', '-C', str(source), 'archive', commit])
    steps = []
    variants = {}
    for variant in ['counted', 'direct', 'packed']:
        tree = output / variant / 'source'
        tree.mkdir(parents=True)
        with tarfile.open(fileobj=io.BytesIO(archive)) as bundle:
            for entry in bundle.getmembers():
                path = Path(entry.name)
                if path.is_absolute() or '..' in path.parts or entry.issym() or entry.islnk():
                    raise RuntimeError('Unsafe source archive entry')
            bundle.extractall(tree)
        for patch in [variant + '.patch', 'identity.patch'] + ([] if variant == 'counted' else ['direct-identity.patch']):
            subprocess.run(['git', 'apply', '--check', str(fixture / patch)], cwd=tree, check=True)
            subprocess.run(['git', 'apply', str(fixture / patch)], cwd=tree, check=True)
        build = output / variant / 'build'
        for label, command in [
            ('configure', ['cmake', '-S', str(tree), '-B', str(build), '-DCMAKE_BUILD_TYPE=MinSizeRel', '-DBUILD_EXAMPLES=OFF', '-DBUILD_TESTS=ON']),
            ('build', ['cmake', '--build', str(build), '--target', 'ab_server', '-j2']),
        ]:
            log = output / variant / (label + '.log')
            with log.open('w') as handle:
                result = subprocess.run(command, stdout=handle, stderr=subprocess.STDOUT)
            steps.append({'variant': variant, 'command': command, 'exit_code': result.returncode, 'log': str(log)})
            (output / 'steps.json').write_text(json.dumps(steps, indent=2) + '\n')
            if result.returncode:
                raise RuntimeError('Reference build failed; inspect ' + str(log))
        binary = build / 'bin_dist/ab_server'
        variants[variant] = {
            'binary': str(binary), 'sha256': sha(binary),
            'source_files': {name: sha(tree / name) for name in spec['original_files']},
            'licenses': {name: sha(tree / name) for name in ['LICENSE-1.MPL', 'LICENSE-2.LGPL']},
        }
    for name, digest in spec['original_files'].items():
        if sha(source / name) != digest:
            raise RuntimeError('Original source changed during qualification')
    result = {'commit': commit, 'fixture_spec_sha256': sha(fixture / 'qualification.json'), 'identity': spec['identity'], 'variants': variants, 'steps': steps, 'scope': spec['scope']}
    (output / 'reference-manifest.json').write_text(json.dumps(result, indent=2) + '\n')
    print(output / 'reference-manifest.json')


if __name__ == '__main__':
    main()
