"""The two providers must agree on observable behavior, including a cancellation race."""
from pathlib import Path
import sys
import unittest

TUTORIALS = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(TUTORIALS.parent / 'sdk' / 'python'))
sys.path.insert(0, str(TUTORIALS))

from advanced.platform_actions.demo import ArmCell, ConveyorCell
from advanced.platform_actions.transfer import MODE, PRESENCE, TRANSFER

ORDER = {'material_id': 'part-7', 'source': 'A', 'destination': 'B'}


class TransferConformanceTests(unittest.TestCase):
    def test_rejected_transfers_leave_both_stations_unchanged(self):
        for provider in (ArmCell, ConveyorCell):
            with self.subTest(cell=provider.__name__):
                device = provider()
                for order in (dict(ORDER, material_id='other'), dict(ORDER, destination='A'),
                              dict(ORDER, source='missing')):
                    self.assertEqual(device.start(TRANSFER, 'order', order).state, 'failed')
                device.set_state(MODE, 'mode', {'mode': 'manual'})
                self.assertEqual(device.start(TRANSFER, 'order', ORDER).state, 'failed')
                self.assertEqual(device.dispatches, 0)
                self.assertEqual(device.stations, {'A': 'part-7', 'B': ''})

    def test_cancel_before_moving_confirms_source(self):
        for provider in (ArmCell, ConveyorCell):
            with self.subTest(cell=provider.__name__):
                device = provider()
                self.assertEqual(device.start(TRANSFER, 'order', ORDER).state, 'running')
                final = device.cancel(TRANSFER, 'order', ORDER)
                self.assertEqual(final.state, 'canceled')
                self.assertEqual(final.result, {'material_id': 'part-7', 'location': 'A'})
                self.assertEqual(device.observe(PRESENCE, 'B').payload['material_id'], '')

    def test_late_cancel_and_recovery_confirm_real_destination(self):
        for provider in (ArmCell, ConveyorCell):
            with self.subTest(cell=provider.__name__):
                device = provider()
                device.start(TRANSFER, 'order', ORDER)
                device.inspect(TRANSFER, 'order', ORDER)
                for _ in range(3):
                    final = device.cancel(TRANSFER, 'order', ORDER)
                    if final.state != 'running':
                        break
                self.assertEqual(final.state, 'succeeded')
                self.assertEqual(final.result, {'material_id': 'part-7', 'location': 'B'})
                self.assertEqual(device.observe(PRESENCE, 'A').payload['material_id'], '')
                self.assertEqual(device.reconcile(TRANSFER, 'order', ORDER), final)
                device.stations['B'] = 'other'
                unknown = device.reconcile(TRANSFER, 'order', ORDER)
                self.assertEqual(unknown.state, 'reconciliation_required')
                self.assertEqual(device.dispatches, 1)
