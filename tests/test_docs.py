"""Every relative link in the repository's Markdown resolves: the file exists and, when the link names a
heading, the target file has that heading. Offline and standard library only."""
import re
import subprocess
import unittest
from pathlib import Path
from urllib.parse import unquote

ROOT = Path(__file__).resolve().parent.parent

# [text](target) and [text](target "title"); images too. Reference-style links are not used in this repository.
LINK = re.compile(r'!?\[(?:[^\[\]]|\[[^\[\]]*\])*\]\(\s*<?([^)\s>]+)>?(?:\s+"[^"]*")?\s*\)')
FENCE = re.compile(r'^\s*(```|~~~)')
HEADING = re.compile(r'^\s{0,3}(#{1,6})\s+(.*?)\s*#*\s*$')
INLINE_CODE = re.compile(r'(`+)(.+?)\1')
EXPLICIT_ANCHOR = re.compile(r'<a\s+(?:name|id)="([^"]+)"', re.I)


def markdown_files():
    """The tracked Markdown files (git ls-files), so scratch files in a working copy are left alone."""
    out = subprocess.run(['git', 'ls-files', '-z', '--', '*.md'], cwd=ROOT, capture_output=True, check=True).stdout
    return sorted(p for p in (ROOT / name for name in out.decode().split('\0') if name) if p.exists())


def prose_lines(text):
    """The lines outside fenced code blocks, with their 1-based line numbers."""
    fenced = None
    for number, line in enumerate(text.splitlines(), 1):
        match = FENCE.match(line)
        if match:
            if fenced is None:
                fenced = match.group(1)
            elif match.group(1) == fenced:
                fenced = None
            continue
        if fenced is None:
            yield number, line


def slug(heading):
    """GitHub's anchor for a heading: lower case, punctuation other than '-' and '_' removed, spaces to '-'."""
    text = INLINE_CODE.sub(lambda m: m.group(2), heading)
    text = re.sub(r'!?\[([^\]]*)\]\([^)]*\)', r'\1', text)  # a link in a heading keeps only its text
    text = re.sub(r'<[^>]+>', '', text).strip().lower()
    return re.sub(r'[^\w\- ]', '', text).replace(' ', '-')


def anchors(path, cache={}):
    if path not in cache:
        found, seen = set(), {}
        text = path.read_text(encoding='utf-8')
        for _, line in prose_lines(text):
            match = HEADING.match(line)
            if match:
                base = slug(match.group(2))
                count = seen.get(base, 0)
                seen[base] = count + 1
                found.add(base if count == 0 else f'{base}-{count}')
        found.update(EXPLICIT_ANCHOR.findall(text))
        cache[path] = found
    return cache[path]


def broken_links():
    problems = []
    for path in markdown_files():
        for number, line in prose_lines(path.read_text(encoding='utf-8')):
            for target in LINK.findall(INLINE_CODE.sub('', line)):
                if re.match(r'^[a-z][a-z0-9+.-]*:', target, re.I):  # http:, mailto: and other schemes
                    continue
                file_part, _, fragment = target.partition('#')
                where = f'{path.relative_to(ROOT).as_posix()}:{number}: {target}'
                resolved = (path.parent / unquote(file_part)).resolve() if file_part else path
                if not resolved.exists():
                    problems.append(f'{where} (no such file)')
                elif fragment and resolved.suffix == '.md' and unquote(fragment).lower() not in anchors(resolved):
                    problems.append(f'{where} (no such heading)')
    return problems


class DocsLinks(unittest.TestCase):
    def test_every_relative_markdown_link_resolves(self):
        problems = broken_links()
        self.assertEqual(problems, [], 'broken Markdown links:\n' + '\n'.join(problems))


if __name__ == '__main__':
    unittest.main()
