<script lang="ts">
	import { onMount, untrack } from 'svelte';
	import { goto } from '$app/navigation';
	import { resolve } from '$app/paths';
	import { page } from '$app/state';
	import {
		ApiError,
		allHosts,
		allNetworks,
		api,
		call,
		type Host,
		type Vm
	} from '#lib/api/client.ts';
	import { Remote, keepFresh } from '#lib/remote.svelte.ts';
	import { MetricsSampler } from '#lib/metrics.svelte.ts';
	import { session } from '#lib/session.svelte.ts';
	import { VM_STATUS, VM_STATUS_HELP } from '#lib/status.ts';
	import { HYPERVISOR, ago, bytes, seconds } from '#lib/format.ts';
	import { expiry } from '#lib/idle.ts';
	import {
		ACTION_LABEL,
		ACTION_PROGRESS,
		VM_ACTIONS,
		jobFinished,
		runVmAction,
		type VmAction
	} from '#lib/vm-actions.ts';
	import ConfirmModal from '#lib/components/ConfirmModal.svelte';
	import Empty from '#lib/components/Empty.svelte';
	import Fact from '#lib/components/Fact.svelte';
	import Icon from '#lib/components/Icon.svelte';
	import Loaded from '#lib/components/Loaded.svelte';
	import Notice from '#lib/components/Notice.svelte';
	import StatusLabel from '#lib/components/StatusLabel.svelte';
	import CommandsTab from './CommandsTab.svelte';
	import MetricsTab from './MetricsTab.svelte';
	import StorageTab from './StorageTab.svelte';

	let { id }: { id: string } = $props();

	// The page re-creates this view for another VM ({#key}), so the id is fixed.
	const vmId = untrack(() => id);
	const path = { params: { path: { vm_id: vmId } } };

	/** A VM can go while its page is open: qarax deletes one that goes unused for its idle timeout. */
	const detail = new Remote(async () => {
		try {
			const [vm, nics, hosts, networks] = await Promise.all([
				call(api.GET('/v1/vms/{vm_id}', path)),
				call(api.GET('/v1/vms/{vm_id}/nics', path)),
				allHosts(),
				allNetworks()
			]);
			return {
				kind: 'found' as const,
				vm,
				nics,
				host: hosts.find((host) => host.id === vm.host_id),
				networkNames: new Map(networks.map((network) => [network.id, network.name]))
			};
		} catch (e) {
			if (e instanceof ApiError && e.status === 404) return { kind: 'gone' as const };
			throw e;
		}
	});
	const found = $derived(
		'data' in detail.state && detail.state.data.kind === 'found' ? detail.state.data : null
	);
	keepFresh(detail.refresh, (event) => event.vm_id === vmId);

	const consoleLog = new Remote(() =>
		call(api.GET('/v1/vms/{vm_id}/console', { ...path, parseAs: 'text' }))
	);

	const TABS = [
		{ id: 'details', label: 'Details' },
		{ id: 'commands', label: 'Commands' },
		{ id: 'storage', label: 'Storage' },
		{ id: 'metrics', label: 'Metrics' },
		{ id: 'console', label: 'Console' },
		{ id: 'log', label: 'Console log' }
	] as const;
	type Tab = (typeof TABS)[number]['id'];
	let tab: Tab = $state('details');

	$effect(() => {
		if (tab === 'log') untrack(() => consoleLog.refresh());
	});

	// The metrics tab reads counters while it is open and the VM runs. What it
	// read stays when the tab closes, so coming back shows a gap, not a blank.
	const sampler = new MetricsSampler(vmId);
	const running = $derived(found?.vm.status === 'running');
	$effect(() => {
		if (tab !== 'metrics' || !running) return;
		return untrack(() => sampler.run());
	});

	/** Actions that can't be taken back ask first, saying what they do. */
	type Drastic = 'force-stop' | 'delete';
	/** What this page does besides a VM's power actions. */
	type Other = 'delete' | 'fork' | 'keepalive';

	type ActionState =
		| { kind: 'idle' }
		| { kind: 'confirming'; action: Drastic }
		| { kind: 'running'; action: VmAction | Other }
		| { kind: 'failed'; message: string };
	let action: ActionState = $state({ kind: 'idle' });

	const message = (e: unknown) => (e instanceof Error ? e.message : String(e));

	async function act(name: VmAction) {
		action = { kind: 'running', action: name };
		try {
			const { finished } = await runVmAction(vmId, name);
			// Free the buttons once the request is in, not when it's done: a VM
			// stays pending while its start job runs, and force stop gives up on it.
			action = { kind: 'idle' };
			void detail.refresh();
			await finished;
		} catch (e) {
			action = { kind: 'failed', message: message(e) };
			void detail.refresh();
		}
	}

	// A VM booted from an image comes from the create page with the job that
	// prepares its image (?job=); it stays pending until that job is done. If
	// the job fails, the control plane marks the VM unknown, which only this
	// page can tell apart from a host that stopped reporting it.
	let creationError: string | null = $state(null);
	// A VM run from a template comes from the run page with the job that ends
	// once its guest agent answers (?run=): until then it may run without
	// taking commands yet.
	type RunWait =
		{ kind: 'none' } | { kind: 'waiting' } | { kind: 'ready' } | { kind: 'failed'; error: string };
	const runJob = page.url.searchParams.get('run');
	let runWait: RunWait = $state(runJob ? { kind: 'waiting' } : { kind: 'none' });
	onMount(() => {
		const job = page.url.searchParams.get('job');
		if (job)
			jobFinished(job).then(
				() => void detail.refresh(),
				(e) => {
					creationError = message(e);
					void detail.refresh();
				}
			);
		if (runJob)
			jobFinished(runJob).then(
				() => {
					runWait = { kind: 'ready' };
					void detail.refresh();
				},
				(e) => {
					runWait = { kind: 'failed', error: message(e) };
					void detail.refresh();
				}
			);
	});

	/** One fork, a VM running when the request returns; its page is where to go next. */
	async function fork() {
		action = { kind: 'running', action: 'fork' };
		try {
			const [forked] = await call(
				api.POST('/v1/vms/{vm_id}/fork', { ...path, body: { count: 1 } })
			);
			action = { kind: 'idle' };
			await goto(resolve('/vms/[id]', { id: forked.id }));
		} catch (e) {
			action = { kind: 'failed', message: message(e) };
		}
	}

	async function keepAlive() {
		action = { kind: 'running', action: 'keepalive' };
		try {
			await call(api.POST('/v1/vms/{vm_id}/keepalive', path));
			action = { kind: 'idle' };
		} catch (e) {
			action = { kind: 'failed', message: message(e) };
		}
		void detail.refresh();
	}

	async function remove() {
		action = { kind: 'running', action: 'delete' };
		try {
			await call(api.DELETE('/v1/vms/{vm_id}', path));
			await goto(resolve('/vms'));
		} catch (e) {
			action = { kind: 'failed', message: message(e) };
		}
	}

	const cancel = () => (action = { kind: 'idle' });

	/** What the status means here: where it runs, or what the status is. */
	function explain(vm: Vm, host: Host | undefined): string {
		if (creationError !== null)
			return 'Creating it failed, so it never got to its host. Delete it, then create it again.';
		if (vm.status === 'running' && host) return `Running on ${host.name}.`;
		return VM_STATUS_HELP[vm.status];
	}

	const OTHER_LABEL: Record<Other, string> = {
		delete: 'Delete',
		fork: 'Fork',
		keepalive: 'Keep alive'
	};
	const OTHER_PROGRESS: Record<Other, string> = {
		delete: 'Deleting…',
		fork: 'Forking…',
		keepalive: 'Keeping alive…'
	};
	const isOther = (name: VmAction | Other): name is Other => name in OTHER_LABEL;

	function label(name: VmAction | Other): string {
		const inProgress = action.kind === 'running' && action.action === name;
		if (isOther(name)) return inProgress ? OTHER_PROGRESS[name] : OTHER_LABEL[name];
		return inProgress ? ACTION_PROGRESS[name] : ACTION_LABEL[name];
	}
</script>

<section class="pf-v6-c-page__main-breadcrumb">
	<div class="pf-v6-c-page__main-body">
		<nav class="pf-v6-c-breadcrumb" aria-label="Breadcrumb">
			<ol class="pf-v6-c-breadcrumb__list" role="list">
				<li class="pf-v6-c-breadcrumb__item">
					<a href={resolve('/vms')} class="pf-v6-c-breadcrumb__link">Virtual machines</a>
				</li>
				<li class="pf-v6-c-breadcrumb__item">
					<span class="pf-v6-c-breadcrumb__item-divider"><Icon name="chevronRight" /></span>
					<span class="pf-v6-c-breadcrumb__link pf-m-current" aria-current="page">
						{found ? found.vm.name : 'Virtual machine'}
					</span>
				</li>
			</ol>
		</nav>
	</div>
</section>

<Loaded remote={detail} what="this VM">
	{#snippet children(data)}
		{#if data.kind === 'gone'}
			<section class="pf-v6-c-page__main-section">
				<div class="pf-v6-c-page__main-body">
					<Empty icon="virtualMachine" title="This VM is gone">
						Someone deleted it, or it had an idle timeout and went unused for that long, which is
						when qarax deletes it.
						{#snippet footer()}
							<div class="pf-v6-c-empty-state__actions">
								<a class="pf-v6-c-button pf-m-primary" href={resolve('/vms')}>
									<span class="pf-v6-c-button__text">See the VMs</span>
								</a>
							</div>
						{/snippet}
					</Empty>
				</div>
			</section>
		{:else}
			{@const { vm, nics, host, networkNames } = data}
			{@const expires = expiry(vm)}
			{@const look = VM_STATUS[vm.status]}
			{@const actions = VM_ACTIONS[vm.status].filter((name) => name !== 'force-stop')}
			{@const canForceStop = VM_ACTIONS[vm.status].includes('force-stop')}
			{@const busy = action.kind === 'running'}
			<section class="pf-v6-c-page__main-section">
				<div class="pf-v6-c-page__main-body">
					<div class="pf-v6-l-split pf-m-gutter pf-m-wrap">
						<div class="pf-v6-l-split__item pf-m-fill">
							<div class="title">
								<h1 class="pf-v6-c-title pf-m-2xl">{vm.name}</h1>
								<StatusLabel {look} />
							</div>
							<p class="pf-v6-c-content--p qx-subtle">{explain(vm, host)}</p>
						</div>
						<div class="pf-v6-l-split__item actions">
							{#each actions as name, i (name)}
								<button
									class="pf-v6-c-button {i === 0 ? 'pf-m-primary' : 'pf-m-secondary'}"
									type="button"
									disabled={busy}
									onclick={() => act(name)}
								>
									<span class="pf-v6-c-button__text">{label(name)}</span>
								</button>
							{/each}
							{#if vm.status === 'running' && vm.guest_agent}
								<button
									class="pf-v6-c-button pf-m-secondary"
									type="button"
									disabled={busy}
									onclick={fork}
								>
									<span class="pf-v6-c-button__text">{label('fork')}</span>
								</button>
							{/if}
							{#if expires}
								<button
									class="pf-v6-c-button pf-m-secondary"
									type="button"
									disabled={busy}
									onclick={keepAlive}
								>
									<span class="pf-v6-c-button__text">{label('keepalive')}</span>
								</button>
							{/if}
							{#if canForceStop}
								<button
									class="pf-v6-c-button pf-m-secondary pf-m-danger"
									type="button"
									disabled={busy}
									onclick={() => (action = { kind: 'confirming', action: 'force-stop' })}
								>
									<span class="pf-v6-c-button__text">{label('force-stop')}</span>
								</button>
							{/if}
							<button
								class="pf-v6-c-button pf-m-link pf-m-danger"
								type="button"
								disabled={busy}
								onclick={() => (action = { kind: 'confirming', action: 'delete' })}
							>
								<span class="pf-v6-c-button__text">{label('delete')}</span>
							</button>
						</div>
					</div>
					{#if creationError !== null}
						<div class="failed">
							<Notice tone="danger" title="Its image couldn't be prepared">
								<span class="message">{creationError}</span>
							</Notice>
						</div>
					{/if}
					{#if runWait.kind === 'failed'}
						<div class="failed">
							<Notice tone="danger" title="It didn't get ready">
								<span class="message">{runWait.error}</span>
							</Notice>
						</div>
					{/if}
					{#if action.kind === 'failed'}
						<div class="failed">
							<Notice tone="danger" title="That didn't work">
								<span class="message">{action.message}</span>
							</Notice>
						</div>
					{/if}
				</div>
			</section>

			<section class="pf-v6-c-page__main-tabs">
				<div class="pf-v6-c-page__main-body">
					<div class="pf-v6-c-tabs" role="region" aria-label="About {vm.name}">
						<ul class="pf-v6-c-tabs__list" role="tablist">
							{#each TABS as t (t.id)}
								<li
									class="pf-v6-c-tabs__item"
									class:pf-m-current={tab === t.id}
									role="presentation"
								>
									<button
										type="button"
										class="pf-v6-c-tabs__link"
										role="tab"
										id="tab-{t.id}"
										aria-selected={tab === t.id}
										aria-controls="tabpanel-{t.id}"
										onclick={() => (tab = t.id)}
									>
										<span class="pf-v6-c-tabs__item-text">{t.label}</span>
									</button>
								</li>
							{/each}
						</ul>
					</div>
				</div>
			</section>

			<section class="pf-v6-c-page__main-section">
				<div class="pf-v6-c-page__main-body">
					<div role="tabpanel" id="tabpanel-{tab}" aria-labelledby="tab-{tab}">
						{#if tab === 'details'}
							<div class="pf-v6-l-grid pf-m-gutter">
								<div class="pf-v6-l-grid__item pf-m-12-col pf-m-6-col-on-xl">
									<div class="pf-v6-c-card pf-m-full-height">
										<div class="pf-v6-c-card__title">
											<h2 class="pf-v6-c-card__title-text">Machine</h2>
										</div>
										<div class="pf-v6-c-card__body">
											<dl class="pf-v6-c-description-list pf-m-horizontal">
												<Fact term="vCPUs">
													{vm.boot_vcpus}
													{#if vm.max_vcpus > vm.boot_vcpus}<span class="qx-subtle">
															, can grow to {vm.max_vcpus}
														</span>{/if}
												</Fact>
												<Fact term="Memory">
													{bytes(vm.memory_size)}
													{#if vm.memory_hotplug_size}<span class="qx-subtle">
															, can grow by {bytes(vm.memory_hotplug_size)}
														</span>{/if}
												</Fact>
												<Fact term="Hypervisor">{HYPERVISOR[vm.hypervisor]}</Fact>
												<Fact term="Boots from">
													{#if vm.image_ref}<span class="qx-mono">
															{vm.image_ref}
														</span>{:else}{vm.boot_mode === 'firmware'
															? 'Firmware'
															: 'A kernel'}{/if}
												</Fact>
												<Fact term="Guest agent">
													{#if vm.guest_agent}On <span class="qx-subtle">
															(qarax can run commands in it)
														</span>{:else}Off{/if}
												</Fact>
												<Fact term="High availability">
													{#if vm.ha_enabled}On <span class="qx-subtle">
															(restarted on another host if its host fails)
														</span>{:else}Off{/if}
												</Fact>
												{#if vm.idle_timeout_secs != null}
													<Fact term="Idle timeout">
														{seconds(vm.idle_timeout_secs)}{#if expires}<span class="qx-subtle">
																, deleted {expires} unless it's used
															</span>{/if}
													</Fact>
													<Fact term="Last used">{ago(vm.last_activity_at)}</Fact>
												{/if}
											</dl>
										</div>
									</div>
								</div>
								<div class="pf-v6-l-grid__item pf-m-12-col pf-m-6-col-on-xl">
									<div class="pf-v6-c-card pf-m-full-height">
										<div class="pf-v6-c-card__title">
											<h2 class="pf-v6-c-card__title-text">Placement</h2>
										</div>
										<div class="pf-v6-c-card__body">
											<dl class="pf-v6-c-description-list pf-m-horizontal">
												<Fact term="Host">
													{#if host}
														<a href={resolve('/hosts/[id]', { id: host.id })}>{host.name}</a>
														<span class="qx-mono qx-subtle">{host.address}</span>
													{:else if vm.host_id}
														<span class="qx-mono">{vm.host_id}</span>
													{:else}
														<span class="qx-subtle">Not placed yet</span>
													{/if}
												</Fact>
												<Fact term="Tags">{vm.tags.length ? vm.tags.join(', ') : 'None'}</Fact>
												{#if vm.description}<Fact term="Description">{vm.description}</Fact>{/if}
												<Fact term="ID"><span class="qx-mono">{vm.id}</span></Fact>
											</dl>
										</div>
									</div>
								</div>
								<div class="pf-v6-l-grid__item pf-m-12-col">
									<div class="pf-v6-c-card">
										<div class="pf-v6-c-card__title">
											<h2 class="pf-v6-c-card__title-text">Network interfaces</h2>
										</div>
										<div class="pf-v6-c-card__body">
											{#if nics.length === 0}
												<p class="qx-subtle">
													None. Add one with <code>qarax vm add-nic</code>, or create the VM with a
													network.
												</p>
											{:else}
												<table
													class="pf-v6-c-table pf-m-compact pf-m-grid-md"
													aria-label="Network interfaces"
												>
													<thead class="pf-v6-c-table__thead">
														<tr class="pf-v6-c-table__tr">
															<th class="pf-v6-c-table__th" scope="col">Device</th>
															<th class="pf-v6-c-table__th" scope="col">MAC address</th>
															<th class="pf-v6-c-table__th" scope="col">IP address</th>
															<th class="pf-v6-c-table__th" scope="col">Network</th>
															<th class="pf-v6-c-table__th" scope="col">Type</th>
														</tr>
													</thead>
													<tbody class="pf-v6-c-table__tbody">
														{#each nics as nic (nic.id)}
															<tr class="pf-v6-c-table__tr">
																<td class="pf-v6-c-table__td qx-mono" data-label="Device">
																	{nic.device_id}
																</td>
																<td class="pf-v6-c-table__td qx-mono" data-label="MAC address">
																	{nic.mac_address ?? ''}
																</td>
																<td class="pf-v6-c-table__td qx-mono" data-label="IP address">
																	{nic.ip_address ?? ''}
																</td>
																<td class="pf-v6-c-table__td" data-label="Network">
																	{#if nic.network_id}
																		<a href={resolve('/networks/[id]', { id: nic.network_id })}>
																			{networkNames.get(nic.network_id) ?? nic.network_id}
																		</a>
																	{:else}
																		<span class="qx-subtle">None</span>
																	{/if}
																</td>
																<td class="pf-v6-c-table__td" data-label="Type">
																	{nic.interface_type}
																</td>
															</tr>
														{/each}
													</tbody>
												</table>
											{/if}
										</div>
									</div>
								</div>
							</div>
						{:else if tab === 'commands'}
							<CommandsTab {vm} gettingReady={runWait.kind === 'waiting'} onran={detail.refresh} />
						{:else if tab === 'storage'}
							<StorageTab {vm} />
						{:else if tab === 'metrics'}
							<MetricsTab {vm} {sampler} />
						{:else if tab === 'console'}
							<div class="pf-v6-c-card">
								<div class="pf-v6-c-card__body">
									{#if vm.status === 'running' || vm.status === 'paused'}
										<!-- xterm.js is most of this page's code; load it for the console only. -->
										{#await import('#lib/components/Console.svelte')}
											<p class="qx-subtle">Loading the console…</p>
										{:then { default: Console }}
											<Console vmId={vm.id} token={session.token} />
										{/await}
									{:else}
										<p class="qx-subtle">
											The console is there while {vm.name} runs. Start it, then come back here to attach.
										</p>
									{/if}
								</div>
							</div>
						{:else}
							<div class="pf-v6-c-card">
								<div class="pf-v6-c-card__header">
									<div class="pf-v6-c-card__actions">
										<button
											class="pf-v6-c-button pf-m-secondary"
											type="button"
											onclick={consoleLog.refresh}
										>
											<span class="pf-v6-c-button__text">Refresh</span>
										</button>
									</div>
									<div class="pf-v6-c-card__title">
										<h2 class="pf-v6-c-card__title-text">Console log</h2>
									</div>
								</div>
								<div class="pf-v6-c-card__body">
									<p class="qx-subtle log-intro">
										What {vm.name} has written to its serial console log.
									</p>
									<Loaded remote={consoleLog} what="the console log">
										{#snippet children(text)}
											<div class="pf-v6-c-code-block">
												<div class="pf-v6-c-code-block__content">
													<pre class="pf-v6-c-code-block__pre log"><code
															class="pf-v6-c-code-block__code">{text || 'The log is empty.'}</code
														></pre>
												</div>
											</div>
										{/snippet}
									</Loaded>
								</div>
							</div>
						{/if}
					</div>
				</div>
			</section>

			{#if action.kind === 'confirming'}
				{@const drastic = action.action}
				<ConfirmModal
					title={drastic === 'delete' ? `Delete ${vm.name}?` : `Force stop ${vm.name}?`}
					confirm={drastic === 'delete' ? 'Delete' : 'Force stop'}
					onconfirm={() => (drastic === 'delete' ? remove() : act('force-stop'))}
					oncancel={cancel}
				>
					{#if drastic === 'delete'}
						Its snapshots and backups are deleted with it, and so are disks nothing else uses. This
						can't be undone.
					{:else}
						Its guest gets no chance to shut down, like pulling the power cord. Stop lets it shut
						down cleanly.
					{/if}
				</ConfirmModal>
			{/if}
		{/if}
	{/snippet}
</Loaded>

<style>
	.title {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		gap: var(--pf-t--global--spacer--md);
		margin-bottom: var(--pf-t--global--spacer--sm);
	}

	.actions {
		display: flex;
		flex-wrap: wrap;
		align-items: flex-start;
		gap: var(--pf-t--global--spacer--sm);
	}

	.failed {
		margin-top: var(--pf-t--global--spacer--md);
	}

	/* Errors from a node can span lines (a command's output, say). */
	.message {
		white-space: pre-wrap;
		overflow-wrap: anywhere;
	}

	.log-intro {
		margin-bottom: var(--pf-t--global--spacer--md);
	}

	.log {
		max-height: 32rem;
		overflow: auto;
		white-space: pre-wrap;
	}
</style>
