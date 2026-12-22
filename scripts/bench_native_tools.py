"""Replays real commits through three sets of file tools and counts what each one costs. No model is called.

For each commit, a scripted "ideal model" knows exactly what to change. It has to be shown a line before it may change
it, it makes the change with one set of tools, and it runs one command at the end. The files must then be byte for byte
what the commit made them, or the commit counts as a miss. What is counted is what a model would have written, what the
tools sent back, and how much conversation was sent again with every round.

    claude    Grep, Read, Edit, Write and Bash as Claude Code words them, emulated here with their shortest arguments
    do        Ringo's `do` tool, the real binary over stdio MCP (`ringo do --mcp`)
    old       the local worker's JSON tools, the real worker (`ringo local-worker`) against a scripted endpoint
    native    the same worker with `--native-tools`

`claude` and `do` are each played twice: with everything that can go together in one round, and with one call or step a
round. The scripts are ideal on every side, so this measures the tools and not how well a model uses them.

Works on a private clone in a temporary folder; the repository given is only read.

    python3 scripts/bench_native_tools.py --repo . --repo ../gpui --commits 100
"""
import argparse
import http.server
import json
import re
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

try:
    import tiktoken

    _ENCODING = tiktoken.get_encoding('o200k_base')
    TOKENIZER = 'o200k_base'

    def tokens(text):
        return len(_ENCODING.encode(text, disallowed_special=()))
except Exception:  # not installed, or no copy of the vocabulary and no network
    TOKENIZER = 'four bytes a token'

    def tokens(text):
        return (len(text.encode()) + 3) // 4

AROUND = 20  # lines read on each side of a change, by both sides
CHECK = 'git diff --stat'
DEFINITION = re.compile(r'^\s*(?:pub(?:\([^)]*\))?\s+|export\s+|default\s+|async\s+|static\s+|unsafe\s+|const\s+(?=fn))*'
                        r'(?:fn|def|class|struct|enum|trait|function|func|mod|macro_rules!)\s+([A-Za-z_]\w*)')
WORD = re.compile(r'\w')


# ---------------------------------------------------------------- what a commit changed

class Hunk:
    """`old` lines from `at` (1-based) become `new`; with no `old`, `new` goes in below line `at`."""

    def __init__(self, at, old, new):
        self.at, self.old, self.new = at, old, new

    @property
    def end(self):
        return self.at + len(self.old) - 1 if self.old else self.at


def git(repo, *args, check=True):
    done = subprocess.run(['git', '-C', str(repo), *args], capture_output=True, check=False)
    if check and done.returncode:
        raise RuntimeError(done.stderr.decode(errors='replace').strip())
    return done.stdout.decode()


def hunks_of(repo, commit, path):
    """The changes to one file, or None when it is not plain text with a last newline."""
    out = git(repo, 'diff', '--no-ext-diff', '--no-color', '-U0', '--inter-hunk-context=2', f'{commit}^', commit, '--', path)
    if 'Binary files' in out or '\\ No newline' in out or '\r' in out:
        return None
    hunks = []
    for line in out.split('\n'):
        head = re.match(r'@@ -(\d+)(?:,(\d+))? \+\d+(?:,\d+)? @@', line)
        if head:
            hunks.append(Hunk(int(head[1]), [], []))
        elif hunks and line[:1] in ('-', ' '):
            hunks[-1].old.append(line[1:])
            if line[0] == ' ':
                hunks[-1].new.append(line[1:])
        elif hunks and line[:1] == '+':
            hunks[-1].new.append(line[1:])
    return hunks


def commits_of(repo, count, max_files=8, max_lines=400):
    """The newest commits of ordinary size that only edit, add or delete text files: (commit, {path: (status, hunks)})."""
    found = []
    for commit in git(repo, 'log', '--no-merges', '--format=%H', f'-{count * 6}').split():
        if len(found) == count:
            break
        listed = git(repo, 'diff', '--no-renames', '--name-status', '-z', f'{commit}^', commit, check=False).split('\0')
        files = dict(zip(listed[1::2], listed[0::2]))
        if not files or len(files) > max_files or set(files.values()) - set('MAD') or 'M' not in files.values():
            continue
        try:
            changes = {path: (status, hunks_of(repo, commit, path)) for path, status in files.items()}
        except (RuntimeError, UnicodeDecodeError):
            continue
        if any(not hunks for _, hunks in changes.values()):
            continue
        if sum(len(h.old) + len(h.new) for _, hunks in changes.values() for h in hunks) <= max_lines:
            found.append((commit, changes))
    return found


# ---------------------------------------------------------------- the smallest way to say one change

def middle(old, new):
    """What differs between two lines, widened to whole words: (start, end in old, end in new)."""
    start = 0
    while start < min(len(old), len(new)) and old[start] == new[start]:
        start += 1
    tail = 0
    while tail < min(len(old), len(new)) - start and old[-1 - tail] == new[-1 - tail]:
        tail += 1
    while start and WORD.match(old[start - 1]):
        start -= 1
    while tail and WORD.match(old[len(old) - tail]):
        tail -= 1
    return start, len(old) - tail, len(new) - tail


def shortest_swap(hunk, unique):
    """(old, new) inside a one-line change such that `unique(old)`, or None."""
    if len(hunk.old) != 1 or len(hunk.new) != 1:
        return None
    old, new = hunk.old[0], hunk.new[0]
    start, end, new_end = middle(old, new)
    while True:
        if old[start:end].strip() and unique(old[start:end]):
            return old[start:end], new[start:new_end]
        if start == 0 and end == len(old):
            return None
        if start:
            start -= 1
            while start and WORD.match(old[start - 1]) and WORD.match(old[start]):
                start -= 1
        if end < len(old):
            end, new_end = end + 1, new_end + 1
            while end < len(old) and WORD.match(old[end]) and WORD.match(old[end - 1]):
                end, new_end = end + 1, new_end + 1


# ---------------------------------------------------------------- the ideal model, once for each set of tools

def clue(lines, hunk):
    """What a model would look for to find this place: ('name', the definition it is in, as declared) or ('text', words)."""
    for i in range(min(hunk.at, len(lines)) - 1, -1, -1):
        name = DEFINITION.match(lines[i])
        if name:
            return 'name', name[1], name[0].strip()
    for line in hunk.old or lines[max(hunk.at - 1, 0):hunk.at]:
        if len(line.strip()) > 8:
            return 'text', line.strip()[:60], line.strip()[:60]
    return None


def windows(hunks, total):
    spans = []
    for hunk in hunks:
        low, high = max(1, hunk.at - AROUND), min(total, hunk.end + AROUND)
        if spans and low <= spans[-1][1] + 1:
            spans[-1][1] = max(spans[-1][1], high)
        else:
            spans.append([low, high])
    return spans


def play_claude(root, changes, one_by_one):
    """Yields rounds of calls; each call is (name, arguments) and gets its result back."""
    def rounds(calls):
        return [[call] for call in calls] if one_by_one else [calls] if calls else []

    look, read, change = [], [], []
    for path, (status, hunks) in changes.items():
        full = str(root / path)
        if status == 'A':
            change.append(('Write', {'file_path': full, 'content': '\n'.join(hunks[0].new) + '\n'}))
            continue
        if status == 'D':
            continue
        text = (root / path).read_text()
        lines = text.split('\n')[:-1]
        for words in dict.fromkeys(c[2] for c in (clue(lines, h) for h in hunks) if c):
            look.append(('Grep', {'pattern': re.escape(words).replace('\\ ', ' '), 'path': full, 'output_mode': 'content'}))
        for low, high in windows(hunks, len(lines)):
            args = {'file_path': full, 'offset': str(low), 'limit': str(high - low + 1)}
            read.append(('Read', {'file_path': full} if (low, high) == (1, len(lines)) else args))
        for hunk in reversed(hunks):  # from the end, so that line numbers above stay as they are
            swap = shortest_swap(hunk, lambda part, text=text: text.count(part) == 1)
            if not swap:
                start, end = (hunk.at - 1, hunk.end) if hunk.old else (hunk.at, hunk.at)
                low, high = start, end
                while text.count('\n'.join(lines[low:high])) != 1 or not ''.join(lines[low:high]).strip():
                    if low and (start - low <= high - end or high == len(lines)):
                        low -= 1
                    elif high < len(lines):
                        high += 1
                    else:
                        break
                swap = ('\n'.join(lines[low:high]), '\n'.join(lines[low:start] + hunk.new + lines[end:high]))
                if not hunk.new and low == start and high == end:  # deleted lines take their newline along
                    swap = (swap[0] + '\n', '')
            change.append(('Edit', {'file_path': full, 'old_string': swap[0], 'new_string': swap[1]}))
            assert text.count(swap[0]) == 1, (path, swap)
            text = text.replace(swap[0], swap[1], 1)
            lines = text.split('\n')[:-1]
    gone = [str(path) for path, (status, _) in changes.items() if status == 'D']
    last = f'rm {" ".join(gone)} && {CHECK}' if gone else CHECK
    for calls in rounds(look) + rounds(read) + rounds(change) + [[('Bash', {'command': last})]]:
        yield calls


def run_claude(root, name, args):
    """One of Claude Code's tools, with the wording it answers in."""
    if name == 'Bash':
        done = subprocess.run(args['command'], shell=True, cwd=root, capture_output=True, text=True, check=False)
        return (done.stdout + done.stderr)[:30000]
    path = Path(args['file_path'] if name != 'Grep' else args['path'])
    if name == 'Write':
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(args['content'])
        return f'File created successfully at: {path}'
    text = path.read_text()
    if name == 'Edit':
        assert text.count(args['old_string']) == 1
        path.write_text(text.replace(args['old_string'], args['new_string'], 1))
        return f'The file {path} has been updated successfully.'
    lines = text.split('\n')[:-1]
    if name == 'Grep':
        found = [f'{i}:{line}' for i, line in enumerate(lines, 1) if re.search(args['pattern'], line)]
        return '\n'.join(found[:250])
    low = int(args.get('offset', 1))
    return '\n'.join(f'{i}\t{line}' for i, line in enumerate(lines[low - 1:low - 1 + int(args.get('limit', 2000))], low))


def shown(reply):
    """The numbered lines in a `do` reply, by file."""
    seen, path = {}, None
    for line in reply.split('\n'):
        number = re.match(r'(\d+)(?: |$)', line)
        # a stretch is under `== path:10-40 …`, what a search found under its path alone
        head = re.match(r'(?:== )?([^\s:]+)(?::[\d,-]+)?(?: |$)', line)
        if number and path:
            seen.setdefault(path, set()).add(int(number[1]))
        elif head and (line.startswith('== ') or line == head[1]):
            path = head[1]
    return seen


def heredoc(lines):
    end = next(word for word in ('END', 'EOT', 'STOP', 'DONE') if word not in (l.strip() for l in lines))
    return f' <<{end}\n' + ''.join(line + '\n' for line in lines) + end


def told(lines, hunk, seen):
    """Whether the lines a change goes by were shown. A blank one comes without a number: the line above it counts."""
    need = set()
    for at in range(max(hunk.at, 1), max(hunk.end, 1) + 1):
        while at > 1 and not lines[at - 1].strip():
            at -= 1
        need.add(at)
    return need <= seen


def play_do(root, changes, one_by_one):
    """Yields scripts; each gets its reply back."""
    looks, texts = [], {}
    for path, (status, hunks) in changes.items():
        if status != 'M':
            continue
        lines = texts[path] = (root / path).read_text().split('\n')[:-1]
        clues = list(dict.fromkeys(c[:2] for c in (clue(lines, h) for h in hunks) if c))
        names = [what for kind, what in clues if kind == 'name']
        looks += [f'show {path}#{",".join(names)}'] if names else []
        looks += [f'find "{what}" in {path}' for kind, what in clues if kind == 'text']
    seen = {}

    def note(reply):
        for path, numbers in shown(reply or '').items():
            seen.setdefault(path, set()).update(numbers)

    for script in looks if one_by_one else ['\n'.join(looks)] if looks else []:
        note((yield script))
    # what a name did not bring up is asked for by its lines
    more = []
    for path, lines in texts.items():
        missing = [h for h in changes[path][1] if not told(lines, h, seen.get(path, set()))]
        if missing:
            more.append(f'show {path}:' + ','.join(f'{a}-{b}' for a, b in windows(missing, len(lines))))
    for script in more if one_by_one else ['\n'.join(more)] if more else []:
        note((yield script))
    steps = []
    for path, (status, hunks) in changes.items():
        if status == 'A':
            steps.append(f'write {path}{heredoc(hunks[0].new)}')
        elif status == 'D':
            steps.append(f'delete {path}')
        else:
            for hunk in hunks:
                where = f'{path}:{hunk.at}' + (f'-{hunk.end}' if hunk.end > hunk.at else '')
                swap = shortest_swap(hunk, lambda part, line=''.join(hunk.old): line.count(part) == 1)
                if swap and all(s == s.strip() and s and '==>' not in s and '<<' not in s for s in swap):
                    steps.append(f'edit {where} {swap[0]} ==> {swap[1]}')
                elif not hunk.old:
                    steps.append((f'after {where}' if hunk.at else f'before {path}:1') + heredoc(hunk.new))
                elif not hunk.new:
                    steps.append(f'delete {where}')
                else:
                    steps.append(f'edit {where}{heredoc(hunk.new)}')
    steps.append(f'run {CHECK}')
    for script in steps if one_by_one else ['\n'.join(steps)]:
        yield script


# ---------------------------------------------------------------- counting

class Count:
    """What one commit cost. `carried` leaves out the agent's own system prompt; the rounds say how often it is sent."""

    def __init__(self, fixed=0):
        self.rounds, self.written, self.returned, self.carried = 0, 0, 0, 0
        self.fixed, self.talk = fixed, 0
        self.seconds = []

    def round(self, written, returned):
        self.rounds += 1
        self.carried += self.fixed + self.talk
        self.written += written
        self.returned += returned
        self.talk += written + returned

    def answer(self):
        """The last round, in which the model has nothing more to do."""
        self.round(0, 0)
        return self


def count_claude(root, changes, one_by_one):
    count = Count()
    for calls in play_claude(root, changes, one_by_one):
        # names and values as they are, which is less than any wire format
        written = sum(tokens(name) + sum(tokens(k) + tokens(v) for k, v in args.items()) for name, args in calls)
        count.round(written, sum(tokens(run_claude(root, name, args)) for name, args in calls))
    return count.answer()


class Server:
    """`ringo do --mcp` for one conversation."""

    def __init__(self, ringo, root, state):
        self.proc = subprocess.Popen(
            [ringo, 'do', '--mcp', '--edit', '--run', '--repo', str(root), '--state', str(state)],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        self.ask('initialize')
        tool = self.ask('tools/list')['tools'][0]
        self.fixed = tokens(json.dumps({k: tool[k] for k in ('name', 'description', 'inputSchema')}))

    def ask(self, method, **params):
        self.proc.stdin.write(json.dumps({'jsonrpc': '2.0', 'id': 1, 'method': method, 'params': params}) + '\n')
        self.proc.stdin.flush()
        return json.loads(self.proc.stdout.readline())['result']

    def close(self):
        self.proc.stdin.close()
        self.proc.wait()


def drive(play, answer):
    """Runs a generator of scripts, sending each reply back in."""
    reply = None
    try:
        while True:
            reply = answer(play.send(reply))
    except StopIteration:
        pass


def count_do(ringo, root, state, changes, one_by_one):
    server = Server(ringo, root, state)
    count = Count(server.fixed)

    def answer(script):
        start = time.perf_counter()
        reply = server.ask('tools/call', name='do', arguments={'steps': script})['content'][0]['text']
        if not script.endswith(f'run {CHECK}'):  # the command's own time is not the tool's
            count.seconds.append(time.perf_counter() - start)
        count.round(tokens('do') + tokens('steps') + tokens(script), tokens(reply))
        return reply

    drive(play_do(root, changes, one_by_one), answer)
    server.close()
    return count.answer()


class Endpoint(http.server.BaseHTTPRequestHandler):
    """A model endpoint that answers from a script."""

    def do_POST(self):  # noqa: N802 (the name http.server calls)
        body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        message = self.server.reply(body)
        said = json.dumps({'choices': [{'message': {'role': 'assistant', **message}, 'finish_reason': 'stop'}],
                           'usage': {'prompt_tokens': 1, 'completion_tokens': 1}}).encode()
        self.send_response(200)
        self.send_header('Content-Length', str(len(said)))
        self.end_headers()
        self.wfile.write(said)

    def log_message(self, *_):
        pass


def said_tokens(message):
    calls = [{'name': c['function']['name'], 'arguments': c['function']['arguments']} for c in message.get('tool_calls') or []]
    return tokens(message.get('content') or '') + sum(tokens(json.dumps(c, ensure_ascii=False)) for c in calls)


def count_worker(ringo, root, state, changes, native):
    """The real worker, one whole turn. Counted from the requests it sends."""
    count = Count()
    if native:
        play = play_do(root, changes, False)
    else:
        play = play_old(root, changes)
    sent = []

    def reply(body):
        messages = body['messages']
        carried = sum(said_tokens(m) for m in messages) + sum(tokens(json.dumps(t)) for t in body.get('tools') or [])
        count.rounds += 1
        count.carried += carried
        count.returned += sum(tokens(m['content']) for m in messages[len(sent):] if m['role'] != 'assistant' and sent)
        try:
            step = play.send(messages[-1]['content'] if sent else None)
            message = {'content': f'```do\n{step}\n```'} if native else {'content': '', 'tool_calls': step}
        except StopIteration:
            message = {'content': 'Done.'}
        sent[:] = messages
        count.written += said_tokens(message)
        return message

    server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Endpoint)
    server.reply = reply
    threading.Thread(target=server.serve_forever, daemon=True).start()
    args = [ringo, 'local-worker', '--dir', str(state), '--cwd', str(root), '--mode', 'auto', '--allow-commands',
            '--window', '4000000', '--url', f'127.0.0.1:{server.server_port}/v1/chat/completions',
            '--prompt', 'Make the change in the files of this project.', *(['--native-tools'] if native else [])]
    done = subprocess.run(args, capture_output=True, text=True, check=False)
    server.shutdown()
    server.server_close()
    if done.returncode:
        raise RuntimeError(f'worker: {done.stdout[-500:]}{done.stderr[-500:]}')
    return count


def play_old(root, changes):
    """The worker's JSON tools: a file can only be read whole or in part, and only be written whole."""
    def call(name, args):
        return {'id': f'c{call.n}', 'type': 'function', 'function': {'name': name, 'arguments': json.dumps(args, ensure_ascii=False)}}

    call.n = 0
    reads, writes = [], []
    for path, (status, hunks) in changes.items():
        if status == 'D':
            continue
        lines = [] if status == 'A' else (root / path).read_text().split('\n')[:-1]
        if status == 'M':
            reads.append(call('read_file', {'path': path}))
        for hunk in reversed(hunks):
            at = hunk.at - 1 if hunk.old else hunk.at
            lines[at:at + len(hunk.old)] = hunk.new
        writes.append(call('write_file', {'path': path, 'content': '\n'.join(lines) + '\n'}))
    gone = [path for path, (status, _) in changes.items() if status == 'D']
    yield reads
    yield writes
    yield [call('run_command', {'command': f'rm {" ".join(gone)} && {CHECK}' if gone else CHECK})]


# ---------------------------------------------------------------- running it

SIDES = ('claude, one call a round', 'claude, batched', 'do, one step a round', 'do', 'old worker', 'native worker')


def same(repo, root, commit, changes):
    for path, (status, _) in changes.items():
        here = root / path
        if status == 'D':
            if here.exists():
                return False
        elif not here.is_file() or here.read_bytes() != subprocess.run(
                ['git', '-C', str(repo), 'show', f'{commit}:{path}'], capture_output=True, check=True).stdout:
            return False
    return True


def bench(ringo, repo, count, room):
    root, rows, misses = room / 'clone', [], []
    subprocess.run(['git', 'clone', '-q', '--shared', '--no-checkout', str(repo), str(root)], check=True)
    picked = commits_of(root, count)
    for n, (commit, changes) in enumerate(picked):
        row = {'files': len(changes), 'lines': sum(len(h.old) + len(h.new) for _, hs in changes.values() for h in hs)}
        for side in SIDES:
            git(root, 'checkout', '-q', '--force', '--detach', f'{commit}^')
            git(root, 'clean', '-fdq')
            state = room / f'state-{n}-{SIDES.index(side)}'
            try:
                if side.startswith('claude'):
                    row[side] = count_claude(root, changes, 'one' in side)
                elif side.startswith('do'):
                    row[side] = count_do(ringo, root, state, changes, 'one' in side)
                else:
                    row[side] = count_worker(ringo, root, state, changes, side.startswith('native'))
                if not same(root, root, commit, changes):
                    raise RuntimeError('the files are not what the commit made them')
            except Exception as error:
                misses.append({'commit': commit, 'side': side, 'why': f'{type(error).__name__}: {error}'[:600]})
                row.pop(side, None)
        rows.append(row)
        print(f'\r{repo.name}: {n + 1}/{len(picked)}', end='', file=sys.stderr, flush=True)
    print(file=sys.stderr)
    return rows, misses


def median(values):
    return statistics.median(values) if values else 0


def summary(rows, context):
    """Totals over the commits every side finished."""
    whole = [row for row in rows if all(side in row for side in SIDES)]
    out = {'commits': len(whole), 'sides': {}}
    for side in SIDES:
        counts = [row[side] for row in whole]
        out['sides'][side] = {
            'rounds': sum(c.rounds for c in counts), 'median_rounds': median([c.rounds for c in counts]),
            'written': sum(c.written for c in counts), 'returned': sum(c.returned for c in counts),
            'carried': sum(c.carried for c in counts),
            'carried_with_context': sum(c.carried + c.rounds * context for c in counts),
        }
    seconds = [s for row in whole for s in row['do'].seconds]
    out['do_median_ms'] = round(median(seconds) * 1000, 1)
    out['do_worst_ms'] = round(max(seconds, default=0) * 1000, 1)
    return out


def table(result):
    lines = [f'{"":26}{"rounds":>8}{"median":>8}{"written":>11}{"returned":>11}{"carried":>13}{"with context":>15}']
    for side, s in result['sides'].items():
        lines.append(f'{side:26}{s["rounds"]:>8,}{s["median_rounds"]:>8g}{s["written"]:>11,}{s["returned"]:>11,}'
                     f'{s["carried"]:>13,}{s["carried_with_context"]:>15,}')
    return '\n'.join(lines)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split('\n')[0])
    parser.add_argument('--repo', action='append', type=Path, help='a git repository to take commits from (repeatable)')
    parser.add_argument('--ringo', default=str(Path(__file__).resolve().parents[1] / 'cli/target/release/ringo'))
    parser.add_argument('--commits', type=int, default=50, help='commits to replay from each repository')
    parser.add_argument('--context', type=int, default=20000,
                        help='tokens already in the conversation when the change starts, for the last column')
    parser.add_argument('--json', type=Path, help='also write the numbers here (keep it outside the repository)')
    args = parser.parse_args(argv)
    if not Path(args.ringo).is_file():
        parser.error(f'{args.ringo} is not there: build it with `cargo build --release` in cli/')
    report = {'tokenizer': TOKENIZER, 'context': args.context, 'repos': {}}
    for repo in args.repo or [Path(__file__).resolve().parents[1]]:
        repo = repo.resolve()
        with tempfile.TemporaryDirectory(prefix='ringo-bench-') as room:
            rows, misses = bench(args.ringo, repo, args.commits, Path(room).resolve())
        result = summary(rows, args.context)
        report['repos'][repo.name] = {**result, 'misses': misses}
        print(f'\n{repo.name}: {result["commits"]} of {len(rows)} commits, tokens by {TOKENIZER}')
        print(table(result))
        print(f'do: {result["do_median_ms"]} ms a call (median), {result["do_worst_ms"]} ms at worst')
        for miss in misses:
            print(f'miss: {miss["commit"][:10]} {miss["side"]}: {miss["why"][:200]}')
    if args.json:
        args.json.write_text(json.dumps(report, indent=2) + '\n')
    return 0


if __name__ == '__main__':
    sys.exit(main())
