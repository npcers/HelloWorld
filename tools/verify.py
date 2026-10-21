#!/usr/bin/env python3
"""构建后自检：确认改动都落地、dex 完整性正确。CI 里失败会让 workflow 报错。"""
import glob
import hashlib
import os
import struct
import sys
import tempfile
import zipfile
import zlib

OLD_NAME = '小浣熊'
OLD_CERT = 'e69ccc662765790574abee560df4a537381f5591bb0a6625a832ac746e6ef596'


def u32(d, o):
    return struct.unpack_from('<I', d, o)[0]


def main(apk, new_cert, app_name='小猪猪', new_pkg='dev.smallpigpig'):
    tmp = tempfile.mkdtemp()
    zipfile.ZipFile(apk).extractall(tmp)
    fails = []

    def check(cond, msg):
        print(('  ✅ ' if cond else '  ❌ ') + msg)
        if not cond:
            fails.append(msg)

    print('【0】包名（共存关键）')
    man = open(os.path.join(tmp, 'AndroidManifest.xml'), 'rb').read()
    check(man.count('dev.raccoon2api'.encode('utf-16-le')) == 0,
          'manifest 里不应再有旧包名 dev.raccoon2api')
    check(man.count(new_pkg.encode('utf-16-le')) >= 3,
          f'manifest 里应有新包名 {new_pkg}（package + 组件名）')

    print('【1】应用名')
    arsc = open(os.path.join(tmp, 'resources.arsc'), 'rb').read()
    check(arsc.count(OLD_NAME.encode()) == 0,
          f"resources.arsc 里不应再有 {OLD_NAME}")
    check(arsc.count(app_name.encode()) >= 1,
          f"resources.arsc 里应有 {app_name}")

    print('【2】SignatureGuard 期望哈希')
    c4 = open(os.path.join(tmp, 'classes4.dex'), 'rb').read()
    check(c4.count(OLD_CERT.encode()) == 0, '旧证书哈希应已被替换')
    check(c4.count(new_cert.encode()) == 1, '新证书哈希应恰好出现 1 次')

    print('【3】各 dex 完整性（adler32 + SHA-1）')
    for f in sorted(glob.glob(os.path.join(tmp, 'classes*.dex'))):
        dd = open(f, 'rb').read()
        ok1 = u32(dd, 8) == (zlib.adler32(dd[12:]) & 0xFFFFFFFF)
        ok2 = dd[12:32] == hashlib.sha1(dd[32:]).digest()
        check(ok1 and ok2, f'{os.path.basename(f)} 完整性')

    print('【4】zip 条目与压缩方式')
    z = zipfile.ZipFile(apk)
    names = [i.filename for i in z.infolist()]
    check('resources.arsc' in names, 'resources.arsc 存在')
    ai = [i for i in z.infolist() if i.filename == 'resources.arsc'][0]
    check(ai.compress_type == 0, 'resources.arsc 必须是 STORED（未压缩）')
    check('classes.dex' in names and 'classes8.dex' in names, '8 个 dex 齐全')

    print()
    if fails:
        print(f'❌ 自检未通过，共 {len(fails)} 项：')
        for f in fails:
            print('   -', f)
        sys.exit(1)
    print('✅ 全部自检通过')


if __name__ == '__main__':
    main(sys.argv[1], sys.argv[2],
         sys.argv[3] if len(sys.argv) > 3 else '小猪猪',
         sys.argv[4] if len(sys.argv) > 4 else 'dev.smallpigpig')
