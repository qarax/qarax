import type { Vm } from './api/client';
import { span } from './format';

/**
 * When qarax deletes a VM for going unused: its idle timeout after its last
 * activity. Only a running VM with a timeout expires (`list_idle` in
 * qarax/src/model/vms.rs), and the reaper looks every few seconds.
 */
export function expiry(vm: Vm, now = Date.now()): string | null {
	if (vm.status !== 'running' || vm.idle_timeout_secs == null) return null;
	const deadline = Date.parse(vm.last_activity_at) + vm.idle_timeout_secs * 1000;
	const left = Math.floor((deadline - now) / 1000);
	return left > 0 ? `in ${span(left)}` : 'any moment now';
}
