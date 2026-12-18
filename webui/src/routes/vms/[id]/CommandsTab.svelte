<script lang="ts">
	import { api, call, type Process, type Vm } from '#lib/api/client.ts';
	import FormControl from '#lib/components/FormControl.svelte';
	import Notice from '#lib/components/Notice.svelte';
	import StatusLabel from '#lib/components/StatusLabel.svelte';

	/**
	 * `gettingReady`: the VM was just run from a template, and its guest agent
	 * hasn't answered yet. `onran` is called after each command, which counts
	 * as the VM's activity.
	 */
	let { vm, gettingReady, onran }: { vm: Vm; gettingReady: boolean; onran: () => void } = $props();

	// Commands run through the guest's shell, so a line reads as it would in a
	// terminal; the API itself takes the command's arguments.
	const EXEC_TIMEOUT_SECS = 60;
	const RUNS_KEPT = 10;

	type Run = {
		seq: number;
		command: string;
		state:
			{ kind: 'running' } | { kind: 'done'; result: Process } | { kind: 'failed'; error: string };
	};
	/** The latest commands run from this page, newest first. */
	let runs: Run[] = $state([]);
	let command = $state('');
	let seq = 0;
	const running = $derived(runs.some((run) => run.state.kind === 'running'));

	async function exec(event: SubmitEvent) {
		event.preventDefault();
		const line = command.trim();
		if (!line || running) return;
		const run = seq++;
		const started: Run = { seq: run, command: line, state: { kind: 'running' } };
		runs = [started, ...runs].slice(0, RUNS_KEPT);
		command = '';
		let state: Run['state'];
		try {
			const result = await call(
				api.POST('/v1/vms/{vm_id}/exec', {
					params: { path: { vm_id: vm.id } },
					// Past the time limit, and the 3 s a stopped command gets
					// before SIGKILL, so that the reply has it exited.
					body: {
						command: line,
						wait_secs: EXEC_TIMEOUT_SECS + 5,
						kill_after_secs: EXEC_TIMEOUT_SECS
					}
				})
			);
			state = { kind: 'done', result };
		} catch (e) {
			state = { kind: 'failed', error: e instanceof Error ? e.message : String(e) };
		}
		runs = runs.map((r) => (r.seq === run ? { ...r, state } : r));
		onran();
	}

	/** Output ends in a newline, which a code block would show as an empty last line. */
	const withoutLastNewline = (text: string) => text.replace(/\n$/, '');

	function exitLook(result: Process) {
		if (result.timed_out)
			return { tone: 'fault' as const, text: `Timed out after ${EXEC_TIMEOUT_SECS} s` };
		if (result.state === 'running') return { tone: 'busy' as const, text: 'Still running' };
		return {
			tone: result.exit_code === 0 ? ('run' as const) : ('fault' as const),
			text: `Exit code ${result.exit_code}`
		};
	}
</script>

<div class="pf-v6-c-card">
	<div class="pf-v6-c-card__title">
		<h2 class="pf-v6-c-card__title-text">Run a command</h2>
	</div>
	<div class="pf-v6-c-card__body">
		{#if !vm.guest_agent}
			<p class="qx-subtle">
				{vm.name} was made without the guest agent, which is what runs commands in a guest. Use its console
				instead.
			</p>
		{:else if gettingReady}
			<p class="qx-subtle">
				{vm.name} is getting ready: it takes commands once its guest agent answers, usually within seconds.
			</p>
		{:else if vm.status !== 'running'}
			<p class="qx-subtle">Commands run while {vm.name} runs.</p>
		{:else}
			<form class="pf-v6-c-form" novalidate onsubmit={exec}>
				<div class="pf-v6-c-form__group">
					<div class="pf-v6-c-form__group-control">
						<div class="pf-v6-c-input-group">
							<div class="pf-v6-c-input-group__item pf-m-fill">
								<FormControl>
									<input
										type="text"
										class="qx-mono"
										autocomplete="off"
										spellcheck="false"
										placeholder="uname -a"
										aria-label="Command"
										aria-describedby="exec-helper"
										bind:value={command}
									/>
								</FormControl>
							</div>
							<div class="pf-v6-c-input-group__item">
								<button class="pf-v6-c-button pf-m-primary" type="submit" disabled={running}>
									<span class="pf-v6-c-button__text">{running ? 'Running…' : 'Run'}</span>
								</button>
							</div>
						</div>
						<div class="pf-v6-c-form__helper-text">
							<div class="pf-v6-c-helper-text" id="exec-helper">
								<div class="pf-v6-c-helper-text__item">
									<span class="pf-v6-c-helper-text__item-text">
										Commands run in the guest's shell (<code>/bin/sh -c</code>), for up to {EXEC_TIMEOUT_SECS}
										s, and show their output and errors together. For a longer one, use
										<code>qarax vm exec {vm.name} --timeout SECONDS -- …</code>.
									</span>
								</div>
							</div>
						</div>
					</div>
				</div>
			</form>
		{/if}
		{#each runs as run (run.seq)}
			<div class="run">
				<div class="run-head">
					<code class="qx-mono command">$ {run.command}</code>
					{#if run.state.kind === 'running'}
						<span class="qx-status qx-subtle">
							<svg
								class="pf-v6-c-spinner pf-m-sm"
								role="progressbar"
								viewBox="0 0 100 100"
								aria-label="Running"
							>
								<circle class="pf-v6-c-spinner__path" cx="50" cy="50" r="45" fill="none" />
							</svg>
							Running
						</span>
					{:else if run.state.kind === 'done'}
						<StatusLabel look={exitLook(run.state.result)} />
					{/if}
				</div>
				{#if run.state.kind === 'failed'}
					<Notice tone="danger" title="It didn't run" plain
						><span class="message">{run.state.error}</span></Notice
					>
				{:else if run.state.kind === 'done'}
					<!-- Signal replies have no output; exec replies always do. -->
					{@const output = withoutLastNewline(run.state.result.output?.text ?? '')}
					{#if output}
						<div class="pf-v6-c-code-block">
							<div class="pf-v6-c-code-block__content">
								<pre class="pf-v6-c-code-block__pre output"><code class="pf-v6-c-code-block__code"
										>{output}</code
									></pre>
							</div>
						</div>
					{:else}
						<p class="qx-subtle">No output.</p>
					{/if}
				{/if}
			</div>
		{/each}
	</div>
</div>

<style>
	/* Errors from a node can span lines (a command's output, say). */
	.message {
		white-space: pre-wrap;
		overflow-wrap: anywhere;
	}

	.run {
		margin-top: var(--pf-t--global--spacer--lg);
	}

	.run-head {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		justify-content: space-between;
		gap: var(--pf-t--global--spacer--sm);
		margin-bottom: var(--pf-t--global--spacer--sm);
	}

	.command {
		overflow-wrap: anywhere;
	}

	.output {
		max-height: 24rem;
		overflow: auto;
		white-space: pre-wrap;
	}
</style>
