"""SSH signatures for commits and tags, in OpenSSH's SSHSIG format (the same as `ssh-keygen -Y sign`),
namespace "seri". A signature made here verifies with `ssh-keygen -Y verify -n seri`, and the reverse.

The signed message is the canonical JSON of the commit or tag without its "sig" field.
This seri signs with Ed25519 keys and verifies Ed25519 signatures; other key types are reported as unknown.
"""
import base64
import hashlib
import struct

NAMESPACE = b'seri'
ARMOR_BEGIN, ARMOR_END = '-----BEGIN SSH SIGNATURE-----', '-----END SSH SIGNATURE-----'


class SignError(Exception):
    pass


def _s(b):
    return struct.pack('>I', len(b)) + b


def _read(buf, pos):
    if pos + 4 > len(buf):
        raise SignError('truncated signature')
    n = struct.unpack('>I', buf[pos:pos + 4])[0]
    if pos + 4 + n > len(buf):
        raise SignError('truncated signature')
    return buf[pos + 4:pos + 4 + n], pos + 4 + n


def _signed_data(message, hash_alg):
    h = (hashlib.sha512 if hash_alg == b'sha512' else hashlib.sha256)(message).digest()
    return b'SSHSIG' + _s(NAMESPACE) + _s(b'') + _s(hash_alg) + _s(h)


def sign(message, key_path):
    from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
    from cryptography.hazmat.primitives.serialization import Encoding, PublicFormat, load_ssh_private_key
    try:
        key = load_ssh_private_key(open(key_path, 'rb').read(), password=None)
    except Exception as e:
        raise SignError(f'cannot read the signing key {key_path}: {e}')
    if not isinstance(key, Ed25519PrivateKey):
        raise SignError('this seri signs with Ed25519 SSH keys only (ssh-keygen -t ed25519)')
    pub = key.public_key().public_bytes(Encoding.OpenSSH, PublicFormat.OpenSSH).split()
    pubblob = base64.b64decode(pub[1])
    sig = key.sign(_signed_data(message, b'sha512'))
    blob = (b'SSHSIG' + struct.pack('>I', 1) + _s(pubblob) + _s(NAMESPACE) + _s(b'') + _s(b'sha512')
            + _s(_s(b'ssh-ed25519') + _s(sig)))
    b64 = base64.b64encode(blob).decode()
    return '\n'.join([ARMOR_BEGIN] + [b64[i:i + 70] for i in range(0, len(b64), 70)] + [ARMOR_END])


def _parse(armored):
    lines = [l.strip() for l in armored.strip().splitlines()]
    if not lines or lines[0] != ARMOR_BEGIN or lines[-1] != ARMOR_END:
        raise SignError('not an SSH signature')
    blob = base64.b64decode(''.join(lines[1:-1]))
    if blob[:6] != b'SSHSIG' or struct.unpack('>I', blob[6:10])[0] != 1:
        raise SignError('unsupported SSH signature version')
    pos = 10
    pubblob, pos = _read(blob, pos)
    ns, pos = _read(blob, pos)
    _, pos = _read(blob, pos)
    hash_alg, pos = _read(blob, pos)
    sigblob, pos = _read(blob, pos)
    if ns != NAMESPACE:
        raise SignError(f'signature is for namespace {ns!r}, not seri')
    if hash_alg not in (b'sha512', b'sha256'):
        raise SignError('unsupported hash in signature')
    return pubblob, hash_alg, sigblob


def fingerprint(pubblob):
    return 'SHA256:' + base64.b64encode(hashlib.sha256(pubblob).digest()).decode().rstrip('=')


def _allowed(path, principal):
    """Public key blobs allowed for principal in an OpenSSH allowed_signers file."""
    import fnmatch
    keys = []
    for line in open(path, encoding='utf-8'):
        f = line.split()
        if not f or f[0].startswith('#'):
            continue
        pats = f[0].split(',')
        if not any(fnmatch.fnmatchcase(principal, p) for p in pats):
            continue
        for i, w in enumerate(f[1:], start=1):
            if w.startswith(('ssh-', 'ecdsa-', 'sk-')) and i + 1 < len(f):
                keys.append(base64.b64decode(f[i + 1]))
                break
    return keys


def verify(message, armored, allowed_signers, principal):
    """Returns (ok, description)."""
    from cryptography.exceptions import InvalidSignature
    from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PublicKey
    pubblob, hash_alg, sigblob = _parse(armored)
    ktype, p = _read(pubblob, 0)
    if ktype != b'ssh-ed25519':
        return False, f'{ktype.decode(errors="replace")} signatures are not supported by this seri'
    raw, _ = _read(pubblob, p)
    stype, q = _read(sigblob, 0)
    sig, _ = _read(sigblob, q)
    try:
        Ed25519PublicKey.from_public_bytes(raw).verify(sig, _signed_data(message, hash_alg))
    except InvalidSignature:
        return False, 'BAD signature'
    fp = fingerprint(pubblob)
    if not allowed_signers:
        return False, f'signature is correct but no allowed signers file is set (key {fp})'
    if pubblob not in _allowed(allowed_signers, principal):
        return False, f'signature is correct but key {fp} is not allowed for {principal}'
    return True, f'Good "seri" signature for {principal} with ED25519 key {fp}'
