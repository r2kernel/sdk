"""The bind helper of the live examples waits for a late Ready, and for nothing else."""
from collections import namedtuple
from pathlib import Path
from types import SimpleNamespace
import sys
import unittest
from unittest.mock import patch

TUTORIALS = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(TUTORIALS.parent / 'sdk' / 'python'))
sys.path.insert(0, str(TUTORIALS / 'lib'))

import private_control  # noqa: E402

LATE = {'ok': False, 'binding': {'state': 'codec_context_unavailable'}}
OTHER = {'ok': False, 'binding': {'state': 'codec_identity_mismatch'}}


class Reference(namedtuple('Reference', 'subsystem interface')):
    def format(self):
        return '.'.join(self)


DEPLOYMENT = SimpleNamespace(
    bindings={Reference('app', 'platform'): Reference('compound', 'platform'),
              Reference('compound', 'executor'): Reference('component', 'executor')},
    subsystems={'compound': SimpleNamespace(exports={'platform': None}), 'component': SimpleNamespace(exports={})})


class BindTests(unittest.TestCase):
    def bind(self, replies, **options):
        with patch.object(private_control, 'exchange_control_request', side_effect=replies) as exchange:
            try:
                private_control.bind(DEPLOYMENT, **options)
            finally:
                self.sources = [call.args[0]['source'] for call in exchange.call_args_list]

    def test_a_late_ready_is_retried_and_the_provider_is_bound_before_its_export(self):
        self.bind([LATE, LATE, {'ok': True}, {'ok': True}])
        self.assertEqual(self.sources, ['compound.executor'] * 3 + ['app.platform'])

    def test_a_program_that_never_becomes_ready_and_other_refusals_are_errors(self):
        for reply, options in ((LATE, {'timeout_s': 0}), (OTHER, {}), ({'ok': False, 'error': 'unknown'}, {})):
            with self.subTest(reply=reply), self.assertRaises(RuntimeError):
                self.bind([reply], **options)


if __name__ == '__main__':
    unittest.main()
