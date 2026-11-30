"""Shared safety and candidate identity for disposable macOS runtime checks."""
import hashlib
import json
import os
import pathlib
import re
import sys

def validate_name(value):
    if sys.flags.optimize:
        raise RuntimeError("Run acceptance without Python optimization; assertions are required")
    if not re.fullmatch('[A-Za-z0-9][A-Za-z0-9_-]{0,79}', value):
        raise ValueError('Use a fresh short alphanumeric evidence name')
    if sys.platform != 'darwin':
        raise RuntimeError('These checks require macOS sandbox-exec')
    return value

def candidate_identity(runtime):
    path = pathlib.Path(runtime).resolve(strict=True)
    digest = hashlib.sha256()
    with path.open('rb') as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b''):
            digest.update(chunk)
    stat = path.stat()
    return {'path': str(path), 'sha256': digest.hexdigest(), 'bytes': stat.st_size, 'mtime_ns': stat.st_mtime_ns}

def sandbox_profile():
    home = pathlib.Path.home()
    protected = [home / 'Code', home / 'Security', home / '.rupu', home / 'Library/Application Support/rupuSessions']
    subpaths = ' '.join(('(subpath ' + json.dumps(str(p)) + ')' for p in protected))
    private = ' '.join(('(subpath ' + json.dumps(str(p)) + ')' for p in protected[2:]))
    return '(version 1)\n(allow default)\n(deny network*)\n' + '(deny file-write* ' + subpaths + ')\n' + '(deny file-read* ' + private + ')\n'
