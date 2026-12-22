"""The scripted model of scripts/bench_native_tools.py: what it asks for and what it takes as shown. No binary is run."""
import subprocess
import tempfile
import unittest
from pathlib import Path

from scripts import bench_native_tools as bench


def play(script, *replies):
    """Runs one side's generator over canned replies and gives back everything it wrote."""
    wrote, replies = [next(script)], list(replies)
    while True:
        try:
            wrote.append(script.send(replies.pop(0) if replies else ''))
        except StopIteration:
            return wrote


class Commits(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        self.git('init', '-q')
        self.save('a.py', 'def one():\n    return 1\n\n\ndef two():\n    return 2\n')
        self.save('gone.txt', 'bye\n')
        self.commit()

    def git(self, *args):
        subprocess.run(['git', '-C', str(self.root), '-c', 'user.name=t', '-c', 'user.email=t@example.invalid',
                        '-c', 'commit.gpgsign=false', *args], check=True, capture_output=True)

    def save(self, path, text):
        (self.root / path).write_text(text, newline='\n')

    def commit(self):
        self.git('add', '-A')
        self.git('commit', '-qm', 'x')

    def test_a_commit_is_read_as_hunks(self):
        self.save('a.py', 'def one():\n    return 11\n\n\ndef two():\n    return 2\n\n\nLAST = 3\n')
        self.save('new.txt', 'hi\n')
        (self.root / 'gone.txt').unlink()
        self.commit()
        [(_, changes)] = bench.commits_of(self.root, 5)
        self.assertEqual({path: status for path, (status, _) in changes.items()},
                         {'a.py': 'M', 'new.txt': 'A', 'gone.txt': 'D'})
        first, second = changes['a.py'][1]
        self.assertEqual((first.at, first.end, first.old, first.new), (2, 2, ['    return 1'], ['    return 11']))
        self.assertEqual((second.at, second.old, second.new), (6, [], ['', '', 'LAST = 3']))

    def test_the_same_change_is_said_to_both_sides(self):
        changes = {'a.py': ('M', [bench.Hunk(2, ['    return 1'], ['    return 11'])])}
        self.git('checkout', '-q', '.')
        looks, change = play(bench.play_do(self.root, changes, False),
                             '== a.py:1-2 of 6 in one\n1 def one():\n2     return 1')
        self.assertEqual(looks, 'show a.py#one')
        self.assertEqual(change, f'edit a.py:2 1 ==> 11\nrun {bench.CHECK}')
        rounds = play(bench.play_claude(self.root, changes, False))
        self.assertEqual([[name for name, _ in calls] for calls in rounds], [['Grep'], ['Read'], ['Edit'], ['Bash']])
        self.assertEqual(rounds[2][0][1]['old_string'], '1')  # there is only one in the file

    def test_a_line_not_shown_is_asked_for_first(self):
        changes = {'a.py': ('M', [bench.Hunk(6, ['    return 2'], ['    return 22'])])}
        wrote = play(bench.play_do(self.root, changes, False), 'nothing of use', '== a.py:1-6\n6     return 2')
        self.assertEqual(wrote[:2], ['show a.py#two', 'show a.py:1-6'])


class Replies(unittest.TestCase):
    def test_numbers_count_only_under_a_file(self):
        self.assertEqual(bench.shown('3 loose\n== a.rs:1-2 of 9 in go\n1 fn go() {\n2 }\nsrc/b.rs\n7 hit'),
                         {'a.rs': {1, 2}, 'src/b.rs': {7}})

    def test_a_blank_line_is_shown_with_the_line_above(self):
        lines = ['x', '', 'y']
        self.assertTrue(bench.told(lines, bench.Hunk(2, [], ['z']), {1}))
        self.assertFalse(bench.told(lines, bench.Hunk(3, ['y'], ['z']), {1}))

    def test_a_swap_is_whole_words_and_the_only_one(self):
        line = 'let count = count + 1;'
        swap = bench.shortest_swap(bench.Hunk(1, [line], ['let count = count + 10;']), lambda part: line.count(part) == 1)
        self.assertEqual(swap, ('1', '10'))
        old, new = bench.shortest_swap(bench.Hunk(1, [line], ['let total = count + 1;']), lambda part: line.count(part) == 1)
        self.assertEqual(line.replace(old, new), 'let total = count + 1;')
        self.assertEqual(line.count(old), 1)

    def test_a_heredoc_ends_on_a_word_the_text_does_not_have(self):
        self.assertEqual(bench.heredoc(['a', ' END']), ' <<EOT\na\n END\nEOT')


if __name__ == '__main__':
    unittest.main()
