#!/usr/bin/env python3
"""
从小浣熊原包生成「小猪猪」APK —— 全部等长原地替换，零偏移变化。

用法:
  python3 build_patched_apk.py <原包.apk> <输出.apk> <签名证书SHA256(hex64)> \
      [新应用名] [新上游站点] [新包名]

参数:
  新应用名     必须与原 '小浣熊' 同为 UTF-8 9 字节（3 个汉字），默认 '小猪猪'
  新上游站点   形如 https://example.com ；留空则不改。主机名 ≤17 字符
  新包名       默认 'dev.smallpigpig'（必须与原 'dev.raccoon2api' 同为 15 字符）。
                ★ 这是「与旧版共存」的关键：Android 靠包名区分 App，
                  同包名+不同签名必须先卸载。改包名后两个 App 可同时安装。

改动清单:
  0. 改包名: dex(UTF-8 斜杠/点形) + AndroidManifest.xml(UTF-16) + resources.arsc
  1. resources.arsc + 4 个 dex 里 '小浣熊' -> 新应用名（等长）
  2. classes6.dex 里 3 个上游 URL（仅当给定新站点，且等长可容纳）
  3. classes4.dex 里 SignatureGuard 的证书 SHA-256 期望值（等长 64 字符）
  4. 重算所有被改动 dex 的 adler32(off 8) + SHA-1(off 12)
"""
import hashlib
import struct
import sys
import zipfile
import zlib

OLD_NAME = '小浣熊'
OLD_PKG_DOT = 'dev.raccoon2api'          # 15 字符
CERT_HASH_OLD = 'e69ccc662765790574abee560df4a537381f5591bb0a6625a832ac746e6ef596'

DEX_WITH_NAME = ['classes3.dex', 'classes5.dex', 'classes6.dex', 'classes8.dex']
DEX_WITH_HASH = 'classes4.dex'
DEX_WITH_URLS = 'classes6.dex'

URL_BASE = 'https://xiaohuanxiong.com'
URL_AUTH = 'https://xiaohuanxiong.com/api/web/auth/v1'
URL_LLM = 'https://xiaohuanxiong.com/api/web/llm/v2'


def uleb128(n: int) -> bytes:
    out = bytearray()
    while True:
        b = n & 0x7F
        n >>= 7
        if n:
            out.append(b | 0x80)
        else:
            out.append(b)
            return bytes(out)


def u32(d, o):
    return struct.unpack_from('<I', d, o)[0]


def dex_fix(d: bytes) -> bytes:
    """重算 dex 的 signature(SHA-1@12) 与 checksum(adler32@8)。
    ★ 顺序不能反：checksum 覆盖范围包含 signature 字段。"""
    b = bytearray(d)
    b[12:32] = hashlib.sha1(bytes(b[32:])).digest()
    struct.pack_into('<I', b, 8, zlib.adler32(bytes(b[12:])) & 0xFFFFFFFF)
    return bytes(b)


def dex_string_index(d: bytes, target: str) -> int:
    n = u32(d, 0x38)
    base = u32(d, 0x3c)
    tb = target.encode('utf-8')
    for i in range(n):
        off = u32(d, base + i * 4)
        p = off
        ln = 0
        shift = 0
        while True:
            b = d[p]
            p += 1
            ln |= (b & 0x7F) << shift
            shift += 7
            if not (b & 0x80):
                break
        if ln != len(tb):
            continue
        if d[p:p + ln] == tb:
            return i
    return -1


def replace_dex_string(d: bytes, old: str, new: str) -> bytes:
    ob, nb = old.encode('utf-8'), new.encode('utf-8')
    if len(nb) > len(ob):
        raise ValueError(f'新字符串比原字符串长：{new!r}({len(nb)}B) > {old!r}({len(ob)}B)')
    idx = dex_string_index(d, old)
    if idx < 0:
        raise ValueError(f'在 dex 里找不到字符串 {old!r}')
    b = bytearray(d)
    base = u32(d, 0x3c)
    data_off = u32(d, base + idx * 4)
    enc = uleb128(len(nb)) + nb + b'\x00'
    old_enc_len = len(uleb128(len(ob))) + len(ob) + 1
    b[data_off:data_off + len(enc)] = enc
    b[data_off + len(enc):data_off + old_enc_len] = b'\x00' * (old_enc_len - len(enc))
    return bytes(b)


def rename_package(data: bytes, new_pkg: str) -> bytes:
    """等长改包名：dex 用 UTF-8 斜杠/点形，manifest/arsc 用 UTF-16 点形。"""
    old_dot = OLD_PKG_DOT
    new_dot = new_pkg
    old_slash = old_dot.replace('.', '/')
    new_slash = new_dot.replace('.', '/')

    out = data
    changed = False
    for ob, nb in [(old_dot.encode('utf-8'), new_dot.encode('utf-8')),
                   (old_slash.encode('utf-8'), new_slash.encode('utf-8')),
                   (old_dot.encode('utf-16-le'), new_dot.encode('utf-16-le'))]:
        if ob in out:
            out = out.replace(ob, nb)
            changed = True
    return out, changed


def main(src, dst, cert_hash, app_name='小猪猪', upstream='', new_pkg='dev.smallpigpig'):
    # ---- 0) 校验 ----
    if len(cert_hash) != 64:
        raise SystemExit('❌ 证书 SHA-256 必须 64 位十六进制')
    ob_name, nb_name = OLD_NAME.encode('utf-8'), app_name.encode('utf-8')
    if len(ob_name) != len(nb_name):
        raise SystemExit(f'❌ 新应用名必须是 UTF-8 {len(ob_name)} 字节（3 个汉字）。'
                         f'"{app_name}" 是 {len(nb_name)} 字节。')
    old_pkg_dot, new_pkg_dot = OLD_PKG_DOT, new_pkg
    if len(old_pkg_dot) != len(new_pkg_dot):
        raise SystemExit(f'❌ 新包名必须与原包名同为 {len(old_pkg_dot)} 字符。'
                         f'"{new_pkg_dot}" 是 {len(new_pkg_dot)} 字符。'
                         f'（当前选 {old_pkg_dot} 的等长替代如 dev.smallpigpig）')

    zin = zipfile.ZipFile(src)
    infos = zin.infolist()
    order = [i.filename for i in infos]
    meta = {i.filename: i for i in infos}
    data = {n: zin.read(n) for n in order}
    zin.close()

    log = []
    changed_dex = set()

    # ---- 0) 改包名 ----
    for name in order:
        nd, chg = rename_package(data[name], new_pkg)
        if chg:
            data[name] = nd
            log.append(f'  包名  {name}: {OLD_PKG_DOT} -> {new_pkg}')
            if name.startswith('classes') and name.endswith('.dex'):
                changed_dex.add(name)

    # ---- 1) 改名 ----
    for name in order:
        if ob_name in data[name]:
            cnt = data[name].count(ob_name)
            data[name] = data[name].replace(ob_name, nb_name)
            log.append(f'  改名  {name}: {OLD_NAME} -> {app_name} ×{cnt}')
            if name.startswith('classes') and name.endswith('.dex'):
                changed_dex.add(name)

    # ---- 2) 换上游 ----
    if upstream:
        site = upstream.rstrip('/')
        new_map = [(URL_AUTH, site + '/api/web/auth/v1'),
                   (URL_LLM, site + '/api/web/llm/v2'),
                   (URL_BASE, site)]
        for old, new in new_map:
            if len(new.encode()) > len(old.encode()):
                raise SystemExit(
                    f'❌ 新上游串太长："{new}"({len(new.encode())}B) > "{old}"({len(old.encode())}B)。\n'
                    f'   受原字符串长度限制，主机名最长 17 字符（原 xiaohuanxiong.com 正好 17）。')
        for old, new in new_map:
            data[DEX_WITH_URLS] = replace_dex_string(data[DEX_WITH_URLS], old, new)
            log.append(f'  上游  {DEX_WITH_URLS}: {old} -> {new}')
        changed_dex.add(DEX_WITH_URLS)

    # ---- 3) 证书哈希 ----
    oc, nc = CERT_HASH_OLD.encode(), cert_hash.encode()
    if oc not in data[DEX_WITH_HASH]:
        raise SystemExit(f'❌ {DEX_WITH_HASH} 里找不到旧证书哈希（原包已被改动过？）')
    data[DEX_WITH_HASH] = data[DEX_WITH_HASH].replace(oc, nc)
    log.append(f'  签名  {DEX_WITH_HASH}: {CERT_HASH_OLD[:16]}… -> {cert_hash[:16]}…')
    changed_dex.add(DEX_WITH_HASH)

    # ---- 4) 重算完整性 ----
    for name in sorted(changed_dex):
        data[name] = dex_fix(data[name])
        log.append(f'  完整性 {name}')

    # ---- 5) 重打包 ----
    with zipfile.ZipFile(dst, 'w') as zo:
        for name in order:
            si = meta[name]
            zi = zipfile.ZipInfo(name, date_time=si.date_time)
            zi.compress_type = si.compress_type
            zi.external_attr = si.external_attr
            zi.internal_attr = si.internal_attr
            zi.create_system = si.create_system
            zo.writestr(zi, data[name], compress_type=si.compress_type)

    print('\n'.join(log))
    print(f'\n✅ 已写出 {dst}')


if __name__ == '__main__':
    a = sys.argv
    main(a[1], a[2], a[3],
         app_name=a[4] if len(a) > 4 else '小猪猪',
         upstream=a[5] if len(a) > 5 else '',
         new_pkg=a[6] if len(a) > 6 else 'dev.smallpigpig')
