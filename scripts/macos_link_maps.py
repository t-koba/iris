"""Path-free Apple ld object inventory shared by packaging and release evidence."""
import re

from release_evidence import require

UUID = re.compile(r'[0-9A-F]{8}(?:-[0-9A-F]{4}){3}-[0-9A-F]{12}')
MEMBER = re.compile(r'[A-Za-z0-9_][A-Za-z0-9_.-]*\.o')


def macho_uuid(loads):
    ids = re.findall(r'^\s*uuid (\S+)$', loads, re.M)
    require(len(ids) == 1 and UUID.fullmatch(ids[0].upper()), 'missing or ambiguous Mach-O UUID')
    return ids[0].upper()


def archive_members(stream, source, target, archive, available, arch):
    """Read only the complete Object files table, never symbol or dead-strip text."""
    header = stream.readline().strip()
    require(header.startswith('# Path: ') and (source / header[8:].strip()).resolve() == target.resolve(),
            'link map target mismatch')
    require(stream.readline().strip() == f'# Arch: {arch}'
            and stream.readline().strip() == '# Object files:', 'invalid link map header')
    members = set()
    own_object = False
    for index, line in enumerate(stream):
        if line.strip() == '# Sections:':
            require(own_object, 'missing FFmpeg objects in link map')
            return sorted(members)
        row = re.fullmatch(r'\[\s*(\d+)\]\s+(.+)', line.strip())
        require(row and int(row[1]) == index, 'invalid link map object inventory')
        obj = row[2]
        if re.search(r'(^|/)liblzma\.', obj):
            # Modern ld can insert an archive index before the member name.
            match = re.fullmatch(r'(.*liblzma\.a)(?:\[' + re.escape(arch) + r'\])?(?:\[\d+\])?\(([^()]+)\)', obj)
            require(match and (source / match[1]).resolve() == archive.resolve()
                    and MEMBER.fullmatch(match[2]) and match[2] in available,
                    'unverified liblzma archive member')
            members.add(match[2])
        elif obj.endswith('.o'):
            if not own_object:
                own_object = (source / obj).parent.resolve() == target.parent.resolve()
        else:
            require(obj == 'linker synthesized' or obj.endswith(('.dylib', '.tbd', '.o)'))
                    or '.framework/' in obj, 'unrecognized link map object')
    raise ValueError('incomplete link map object inventory')


def containing_libraries(record, built):
    links = record.get('links')
    require(isinstance(links, dict) and links.keys() == built.keys(), 'incomplete link map inventory')
    containing, uuids = set(), set()
    for name, link in links.items():
        require(isinstance(link, dict) and set(link) == {'uuid', 'sha256', 'map_sha256', 'members'}
                and link['sha256'] == built[name]
                and all(isinstance(link[k], str) and re.fullmatch('[a-f0-9]{64}', link[k])
                        for k in ('sha256', 'map_sha256'))
                and isinstance(link['uuid'], str) and UUID.fullmatch(link['uuid'])
                and link['uuid'] not in uuids, 'invalid link map binding')
        uuids.add(link['uuid'])
        members = link['members']
        require(isinstance(members, list) and all(isinstance(m, str) and MEMBER.fullmatch(m) for m in members)
                and members == sorted(set(members)), 'invalid link map members')
        if members:
            containing.add(name)
    require(containing, 'no linked static liblzma members')
    return containing
