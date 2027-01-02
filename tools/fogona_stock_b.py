"""Recognize complete RETUS -2 partitions left on B after a -21 factory reset.

The old bytes are evidence only. Never copy them into the new firmware.
"""
import fogona_recover as recover
import fogona_repair as repair

# SHA-256 of expanded, zero-padded partitions from the two RETUS factory ZIPs.
# B: U1TFS34.100-35-14-1-2, ZIP SHA-256
# 265f4baa2878ba3993a6d903d43684c71f62734ec5f8f2e9ff5209bc357b96cc
# A: pinned -21. Both cmnlib partitions are unused on this model.
PINS = {
  "abl_b": "711babb5d7b7964ff356a321cb56b91af482eecb650dfbe434797dc24289ee4e",
  "bluetooth_a": "d936105bb0af38012ca08dd8c444da916473f69ff1242d6a719d955725af262f",
  "bluetooth_b": "6646a06617ca9efac5ebc7a4adffdcf5a82657c54a0387cd62fdb70fd8c09578",
  "boot_b": "4bc95fe8abdfeab1d515dc2f7ba6fc1047d3a1f391cd10b386f86c54c0688e9e",
  "devcfg_b": "68eac8d63ceb040eb451723cec47840fb6874d19324ab04d756c0f104fea689d",
  "dsp_a": "76599e61fbbe292af22f349a84c102b8b200f571aa58888d9f69c10c3f623d2a",
  "dsp_b": "76599e61fbbe292af22f349a84c102b8b200f571aa58888d9f69c10c3f623d2a",
  "dtbo_b": "cb17760abfc1a60de91f3f04344be18e3e79cb0ff558100cad92c994784b3482",
  "fsg_a": "e4dc71b1c415a508bbac7ff727a56b3d950c61c72434f88918509a3fe4f52a5e",
  "fsg_b": "3069a3ed7f9d7af8b126e5d0822424bccd161af53a2f6c91032edab2102494d8",
  "hyp_b": "4fdc2461512dc8b708bb86b17e3bcf44176c0fd3f749d57f6495a1bd2d6531ed",
  "init_boot_b": "64a726a34aa9c08a12179d3a87b8652ffb09f7aa8bf489a971c6d28111c97839",
  "keymaster_b": "c65c58fb676421df5cf1d98c14bfb22e9d65405ecbc9f89696896c35ae6dec75",
  "logo_a": "6c59e445a00a9a6f0060ba15055fc2f9aef13a254bf729febe4e255abfebedd0",
  "logo_b": "482a9dcc6a883f65f88a385e58d9c6696246414c6188ceb7d5da27b789a38148",
  "modem_a": "1e42eea5b5190e8ba86a2f3406ae03a0273bc589f0f137a37b435ce7fda05bcb",
  "modem_b": "cb3b54efeeeec9491bf21bd7eae3837531a9efe2429db07ce39a02ada64b33fb",
  "prov_b": "c5bcda224b5e88b07d601189fa23938fa083d60e986a15b6c6d321d4d50f4b98",
  "qupfw_b": "ab62726d4f8aa90a460762f16df038c015fd3bdf2f610d16caa9901f78bb4cb6",
  "recovery_b": "d7911c3f3c1c0e0c0e2594c51f7d7fb6ae8b77cab041468e9e43eb9f553713f9",
  "rpm_b": "164f3238e302ee609accaf2e3228519680d2994b966af14362dd6f19ca74647f",
  "storsec_b": "164ab84e310220ab41845e50bca4d3d5968741ced5cedbc4cd1a0673342e40fe",
  "tz_b": "8d8fd972d1e23d05e6420fb4a9f0e64b8f1669f3b96599937b658829bca3f677",
  "uefisecapp_b": "ef838d9d5a2b3611c70cac5c41f73e0a506ea5bdf2f7caee13c3e93369ed80b2",
  "vbmeta_b": "3d7aebf0543b2e52992d28c9df4d596605dad92171aec7240909284fe293a827",
  "vbmeta_system_b": "0bf1161e64441b7da22b152b61a3096d7caa3d7b260c0cc632f885ba318eb414",
  "vendor_boot_b": "d86c998be1dd680345a416372b72279c6ddcc86e5115e9d6709384a15efe9ed0",
  "xbl_b": "d001619ba461a7dfa86e1e1847ce0d4f4e5ab624ce21aeef078f767a0c0bd44c",
  "xbl_config_b": "57b741fffc87456f71ebe4ab694134939f696d1dbc35196afbf3cb2da86302b0"
}


def check_pin(name, data):
    if name[:-2] in ('cmnlib', 'cmnlib64'):
        if not any(data):
            return
    elif recover.sha(data) == PINS.get(name):
        return
    raise repair.RepairError(f'{name} does not match known RETUS stock. Keep A active.')


def replacement(name, current, desired):
    """Allow a completed copy on retry, never classify arbitrary nonblank data as torn."""
    if len(desired) > len(current):
        raise repair.RepairError(f'{name} is too small.')
    if current == desired.ljust(len(current), b'\0'):
        return False
    check_pin(name, current)
    return True


def plan(directory, report, images):
    state = report['fastboot']
    if (state['current-slot'] != 'a' or state['slot-successful:a'] != 'yes'
            or state['slot-unbootable:a'] != 'no' or state['slot-successful:b'] != 'no'
            or 'a' not in report['firmware_verified']):
        raise repair.RepairError('Require successful pinned A and inactive B after factory reset.')
    entries = {p['name']: p for p in report['parts'] + report['extras']}
    if set(entries) != {part + suffix for part in recover.BLOCKS for suffix in ('_a', '_b')}:
        raise repair.RepairError('Incomplete stock partition map.')
    if any(p['blocks'] != recover.BLOCKS[name[:-2]] for name, p in entries.items()):
        raise repair.RepairError('Unexpected stock partition size.')

    def read(name):
        return recover.verified_backup(directory, report, entries[name])

    existing = {'boot_b': read('boot_b')}
    check_pin('boot_b', existing['boot_b'])
    source = {}
    for part in (*repair.BOOTLOADERS, *repair.AUXILIARY, *repair.EXTRAS):
        name = part + '_b'
        if part in repair.EXTRAS:
            data = read(part + '_a')
            check_pin(part + '_a', data)
            existing[part + '_a'] = data
            desired = data
        else:
            desired = images[part]
        existing[name] = read(name)
        if replacement(name, existing[name], desired):
            source[name] = desired
    return source, existing
