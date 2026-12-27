"""The App side of the transfer example. Only the public platform binding is needed."""
from __future__ import annotations

TRANSFER = 'action.material.transfer.v1'
PRESENCE = 'action.cell.workpiece_presence.v1'
MODE = 'action.cell.mode.v1'


def transfer_order(client, wait_for_update):
    """Submit one order, follow the task and verify the observed workpiece."""
    catalog = client.describe_catalog()
    mode = client.read_observations(MODE) if MODE in catalog else None
    if mode and mode['payload']['mode'] != 'automatic':
        raise RuntimeError('Cell is not in automatic mode')

    order = {'material_id': 'part-7', 'source': 'A', 'destination': 'B'}
    request_key = 'order-7'
    task = client.submit_task(TRANSFER, order, request_key=request_key)
    task_id = task['task_id']
    print(f'  task {task_id}')
    for _ in range(8):
        if task['state'] not in ('queued', 'running'):
            break
        if 'progress' in task:
            print('  running:', task['progress']['phase'])
        wait_for_update()
        task = client.get_task(task_id=task_id)
        if not task or task['task_id'] != task_id:
            raise RuntimeError('Lost the original transfer task')

    if task['state'] != 'succeeded':
        raise RuntimeError(f'Transfer did not complete: {task}')
    # Retry the same request after completion to check the idempotency contract.
    duplicate = client.submit_task(TRANSFER, order, request_key=request_key)
    if duplicate['task_id'] != task_id or duplicate['state'] != 'succeeded':
        raise RuntimeError('Duplicate submission changed the task')
    src = client.read_observations(PRESENCE, order['source'])['payload']
    dst = client.read_observations(PRESENCE, order['destination'])['payload']
    if src['material_id'] or dst['material_id'] != order['material_id']:
        raise RuntimeError('Station observations disagree with the result')
    print('  succeeded:', dst)

    if mode:
        target = client.set_state(MODE, {'mode': 'manual'}, request_key='manual-after-transfer',
                                  revision=mode['desired_revision'])
        wait_for_update()
        observed = client.read_observations(MODE)
        if (observed['desired_revision'] != target['revision'] or observed['desired_state'] != 'succeeded'
                or observed['payload']['mode'] != 'manual'):
            raise RuntimeError('Mode change was not observed')
        print('  observed mode:', observed['payload']['mode'])
    return task
