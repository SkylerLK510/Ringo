"""Tests for scripts/record_replay.py: what it reads from a transcript, what counts as drawn, and how it is averaged."""
import json
import sys
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / 'scripts'))
import record_replay as replay  # noqa: E402


def turn(owner, *events, reply=''):
    return {'owner': owner, 'reply': reply, 'events': [list(e) for e in events]}


class RecordReplay(unittest.TestCase):
    def test_terms_are_what_the_record_builder_calls_terms(self):
        # the Rust test in cli/src/record_select.rs reads the same list
        for text, want in json.loads((ROOT / 'tests/record_terms.json').read_text()):
            self.assertEqual(sorted(replay.terms(text)), want, text)

    def test_a_term_is_drawn_only_when_nothing_in_the_turn_had_shown_it(self):
        turns = [
            turn('start', ('use', 'open pool_size.rs old_name.py'), ('seen', 'MAX_OPEN=4 in lib/queue.rs')),
            turn('look at lib/queue.rs', ('use', 'edit lib/queue.rs MAX_OPEN'), ('seen', 'pool_size.rs'),
                 ('use', 'open pool_size.rs brand_new.rs')),
            turn('go on', ('use', 'run old_name.py on pool_size.rs')),
        ]
        now, later = replay.drawn_terms(turns, 1)
        self.assertEqual(now, {'max_open'})  # the message named the file, a result showed the other, one is new
        self.assertEqual(later, {'old_name.py'})  # the turn before had shown pool_size.rs to whoever started there

    def test_ordinary_words_are_drawn_from_earlier_turns_only(self):
        turns = [turn('start', reply='The limiter drains slowly'),
                 turn('why does it matter', ('seen', 'drains'), reply='Because the limiter drains slowly and patiently')]
        self.assertEqual(replay.drawn_words(turns, 1, {'slowly'}), {'limiter'})

    def test_owner_sentences_leave_out_pasted_text(self):
        turns = [turn('Keep the port at 8443 please. Then stop here.\n{"a": [1, 2], "b": {"c": 4}}'), turn('x y z ' * 400)]
        self.assertEqual(replay.owner_sentences(turns), {'Keep the port at 8443 please.', 'Then stop here.'})

    def test_sessions_that_share_an_owner_message_are_one_group(self):
        a, b, c = ('please run the whole benchmark again', 'and write the results to a table', 'an unrelated question entirely')
        group = replay.groups({'s1': [turn(a)], 's2': [turn(b)], 's3': [turn(a), turn(b)], 's4': [turn(c), turn('ok')],
                               's5': [turn('ok')]})
        self.assertEqual(group, {'s1': 's1', 's2': 's1', 's3': 's1', 's4': 's4', 's5': 's5'})
        self.assertEqual(sorted(replay.by_group([('g', 1.0), ('g', 0.0), ('h', 1.0)])), [0.5, 1.0])

    def test_a_claude_transcript_becomes_turns_as_the_shell_keeps_them(self):
        def said(*blocks):
            return {'type': 'assistant', 'message': {'content': list(blocks)}}

        def result(key, text, failed=False):
            return {'type': 'user', 'message': {'content': [
                {'type': 'tool_result', 'tool_use_id': key, 'content': text, 'is_error': failed}]}}

        build = replay.Builder('claude')
        replay.claude_events([
            {'type': 'user', 'message': {'content': 'fix it<system-reminder>not theirs</system-reminder>'}},
            said({'type': 'text', 'text': 'Looking.'},
                 {'type': 'tool_use', 'id': '1', 'name': 'Read', 'input': {'file_path': '/r/a.py'}}),
            result('1', 'x = 1'),
            said({'type': 'tool_use', 'id': '2', 'name': 'Bash', 'input': {'command': 'make t N=3', 'description': 'Test'}}),
            result('2', 'Exit code 2\nboom', True),
            said({'type': 'tool_use', 'id': '3', 'name': 'Edit', 'input': {'file_path': '/r/a.py'}}),
            result('3', 'ok'),
            said({'type': 'text', 'text': 'Fixed.'}),
            {'type': 'user', 'isMeta': True, 'message': {'content': 'also not theirs'}},
        ], build)
        [got] = build.turns
        self.assertEqual((got['owner'], got['reply'], got['said']), ('fix it', 'Fixed.', ['Looking.']))
        self.assertEqual(got['steps'], ['✗ Test · exit 2', 'Edit a.py'])
        self.assertEqual((got['commands'], got['read'], got['touched']), (['make t N=3'], ['/r/a.py'], ['/r/a.py']))

    def test_a_codex_call_that_only_looks_is_a_read_and_any_other_a_command(self):
        code = 'await tools.exec_command({cmd:"sed -n \'1,9p\' src/a.rs"}); tools.exec_command({cmd:"cargo test -p x"})'
        self.assertEqual(replay.codex_call('exec', code), (['$ cargo test -p x'], ['cargo test -p x'], ['src/a.rs']))
        self.assertEqual(replay.codex_call('wait', '{"id": 1}'), (['wait {"id": 1}'], [], []))

    def test_the_fit_finds_the_feature_that_matters(self):
        rows = [([1, a, b], int(a and i % 10 > 0), 1.0) for i in range(200) for a in (0, 1) for b in (0, 1)]
        base, matters, does_not = replay.fit_logistic(rows, 3)
        self.assertGreater(matters, 3)
        self.assertLess(abs(does_not), 0.2)
        self.assertLess(base, -3)


if __name__ == '__main__':
    unittest.main()
