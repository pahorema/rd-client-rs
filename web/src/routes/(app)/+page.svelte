<script lang="ts" module>
	/** Rows rendered at first and added whenever the end of the list comes near. */
	const ROW_BATCH = 200;

	// Outlives the page so that going back from a torrent finds the list as long as it was,
	// which restoring the scroll position needs.
	let rowLimit = $state(ROW_BATCH);
</script>

<script lang="ts">
	import { torrents as torrentsApi } from '#lib/api/index.js';
	import type { Torrent } from '#lib/api/types.js';
	import { runBulk } from '#lib/bulk.js';
	import ConfirmDialog from '#lib/components/confirm-dialog.svelte';
	import DeleteTorrentDialog from '#lib/components/delete-torrent-dialog.svelte';
	import ShowMore from '#lib/components/show-more.svelte';
	import TorrentProgress from '#lib/components/torrent-progress.svelte';
	import TorrentSettingsDialog from '#lib/components/torrent-settings-dialog.svelte';
	import { Button } from '#lib/components/ui/button/index.js';
	import { Checkbox } from '#lib/components/ui/checkbox/index.js';
	import { Input } from '#lib/components/ui/input/index.js';
	import { Label } from '#lib/components/ui/label/index.js';
	import * as Select from '#lib/components/ui/select/index.js';
	import { Spinner } from '#lib/components/ui/spinner/index.js';
	import * as Table from '#lib/components/ui/table/index.js';
	import { formatDateTime, formatNumber, formatSize } from '#lib/format.js';
	import { live } from '#lib/live.svelte.js';
	import {
		browserStorage,
		filterTorrents,
		loadTorrentSort,
		nextSort,
		saveTorrentSort,
		sortTorrents,
		type TorrentFilter,
		type TorrentSortField
	} from '#lib/torrent-list.js';
	import { cn } from '#lib/utils.js';
	import { resolve } from '$app/paths';
	import ArrowDownIcon from '@lucide/svelte/icons/arrow-down';
	import ArrowUpIcon from '@lucide/svelte/icons/arrow-up';
	import RotateCcwIcon from '@lucide/svelte/icons/rotate-ccw';
	import SearchIcon from '@lucide/svelte/icons/search';
	import SlidersHorizontalIcon from '@lucide/svelte/icons/sliders-horizontal';
	import Trash2Icon from '@lucide/svelte/icons/trash-2';
	import { MediaQuery, SvelteSet } from 'svelte/reactivity';

	let query = $state('');
	let filter = $state<TorrentFilter>('all');
	let sort = $state(loadTorrentSort(browserStorage()));
	const selected = new SvelteSet<string>();
	// Tailwind's `md` breakpoint: only one of the table and the card list exists at a time.
	const desktop = new MediaQuery('min-width: 48rem');

	let deleteOpen = $state(false);
	let retryOpen = $state(false);
	let settingsOpen = $state(false);

	// The event stream sends the full list as soon as it opens; the reconnect banner covers
	// a stream that cannot open.
	const torrents = $derived(live.torrents ?? []);
	const visible = $derived(sortTorrents(filterTorrents(torrents, query, filter), sort));
	const rows = $derived(visible.slice(0, rowLimit));
	// Actions apply to the selected rows the current search and filter show; hidden selections
	// stay selected but are never deleted, retried or changed unseen.
	const selectedTorrents = $derived(visible.filter((t) => selected.has(t.torrentId)));
	// The rows an open dialog acts on, fixed when it opens so live updates can't change them.
	let targets = $state.raw<Torrent[]>([]);
	const allVisibleSelected = $derived(
		visible.length > 0 && selectedTorrents.length === visible.length
	);

	const filters: { value: TorrentFilter; label: string }[] = [
		{ value: 'all', label: 'All' },
		{ value: 'active', label: 'Active' },
		{ value: 'completed', label: 'Completed' },
		{ value: 'error', label: 'Errors' }
	];

	const columns: { field: TorrentSortField; label: string; class?: string }[] = [
		{ field: 'rdName', label: 'Name' },
		{ field: 'category', label: 'Category' },
		{ field: 'priority', label: 'Priority', class: 'text-right' },
		{ field: 'rdSeeders', label: 'Seeders', class: 'text-right' },
		{ field: 'filesCount', label: 'Files', class: 'text-right' },
		{ field: 'downloadsCount', label: 'Downloads', class: 'text-right' },
		{ field: 'rdSize', label: 'Size', class: 'text-right' },
		{ field: 'added', label: 'Added' },
		{ field: 'status', label: 'Status' }
	];

	// Torrents that disappeared (deleted, retried under a new id) leave the selection.
	$effect(() => {
		if (selected.size === 0) {
			return;
		}

		const ids = new Set(torrents.map((t) => t.torrentId));

		for (const id of selected) {
			if (!ids.has(id)) {
				selected.delete(id);
			}
		}
	});

	function sortBy(field: TorrentSortField) {
		rowLimit = ROW_BATCH;
		sort = nextSort(sort, field);
		saveTorrentSort(browserStorage(), sort);
	}

	function toggle(id: string, checked: boolean) {
		if (checked) {
			selected.add(id);
		} else {
			selected.delete(id);
		}
	}

	function toggleAll(checked: boolean) {
		for (const torrent of visible) {
			toggle(torrent.torrentId, checked);
		}
	}

	function openWith(open: () => void) {
		targets = selectedTorrents;
		open();
	}

	function deselectTargets() {
		for (const torrent of targets) {
			selected.delete(torrent.torrentId);
		}
	}

	async function retrySelected() {
		await runBulk(targets, (torrent) => torrentsApi.retry(torrent.torrentId));
	}
</script>

<svelte:head>
	<title>Torrents · RD Client</title>
</svelte:head>

<div class="flex flex-wrap items-center gap-2">
	<h1 class="mr-auto text-xl font-semibold tracking-tight">Torrents</h1>
	<div class="relative w-full sm:w-64">
		<SearchIcon
			class="pointer-events-none absolute top-1/2 left-2.5 size-4 -translate-y-1/2 text-muted-foreground"
		/>
		<Input
			type="search"
			class="pl-8"
			placeholder="Search torrents"
			aria-label="Search torrents"
			bind:value={query}
			oninput={() => (rowLimit = ROW_BATCH)}
		/>
	</div>
	<div class="flex rounded-lg border p-0.5" role="group" aria-label="Filter">
		{#each filters as option (option.value)}
			<Button
				size="sm"
				variant={filter === option.value ? 'secondary' : 'ghost'}
				aria-pressed={filter === option.value}
				onclick={() => {
					rowLimit = ROW_BATCH;
					filter = option.value;
				}}
			>
				{option.label}
			</Button>
		{/each}
	</div>
</div>

<div class="flex flex-wrap items-center gap-2">
	<span class="text-sm text-muted-foreground" role="status">
		{selectedTorrents.length > 0
			? `${selectedTorrents.length} selected`
			: `${visible.length} of ${torrents.length}`}
	</span>
	<div class="ml-auto flex flex-wrap gap-2">
		<Button
			size="sm"
			variant="outline"
			disabled={selectedTorrents.length === 0}
			onclick={() => openWith(() => (settingsOpen = true))}
		>
			<SlidersHorizontalIcon />
			Change settings
		</Button>
		<Button
			size="sm"
			variant="outline"
			disabled={selectedTorrents.length === 0}
			onclick={() => openWith(() => (retryOpen = true))}
		>
			<RotateCcwIcon />
			Retry
		</Button>
		<Button
			size="sm"
			variant="destructive"
			disabled={selectedTorrents.length === 0}
			onclick={() => openWith(() => (deleteOpen = true))}
		>
			<Trash2Icon />
			Delete
		</Button>
	</div>
</div>

{#if live.torrents == null}
	<div class="flex justify-center py-16"><Spinner class="size-6 text-muted-foreground" /></div>
{:else if visible.length === 0}
	<div class="rounded-xl border border-dashed py-16 text-center text-sm text-muted-foreground">
		{torrents.length === 0 ? 'No torrents yet.' : 'No torrents match the current filter.'}
	</div>
{:else if desktop.current}
	<div class="overflow-hidden rounded-xl border">
		<Table.Root aria-label="Torrents" aria-rowcount={visible.length + 1}>
			<Table.Header>
				<Table.Row>
					<Table.Head class="w-10">{@render selectAll('Select all')}</Table.Head>
					{#each columns as column (column.field)}
						<Table.Head
							class={column.class}
							aria-sort={sort.field !== column.field
								? 'none'
								: sort.direction === 'asc'
									? 'ascending'
									: 'descending'}
						>
							<button
								type="button"
								class={cn(
									'inline-flex items-center gap-1 hover:text-foreground',
									column.class?.includes('text-right') && 'flex-row-reverse'
								)}
								onclick={() => sortBy(column.field)}
							>
								{column.label}
								{#if sort.field === column.field}
									{#if sort.direction === 'asc'}
										<ArrowUpIcon class="size-3.5" />
									{:else}
										<ArrowDownIcon class="size-3.5" />
									{/if}
								{/if}
							</button>
						</Table.Head>
					{/each}
				</Table.Row>
			</Table.Header>
			<Table.Body>
				{#each rows as torrent (torrent.torrentId)}
					<Table.Row data-state={selected.has(torrent.torrentId) ? 'selected' : undefined}>
						<Table.Cell>
							<Checkbox
								aria-label="Select {torrent.rdName ?? torrent.hash}"
								checked={selected.has(torrent.torrentId)}
								onCheckedChange={(checked) => toggle(torrent.torrentId, checked)}
							/>
						</Table.Cell>
						<Table.Cell class="max-w-md font-medium break-all whitespace-normal">
							<a
								href={resolve('/(app)/torrent/[id]', { id: torrent.torrentId })}
								class="hover:underline"
							>
								{torrent.rdName ?? torrent.hash}
							</a>
						</Table.Cell>
						<Table.Cell>{torrent.category ?? ''}</Table.Cell>
						<Table.Cell class="text-right tabular-nums">{torrent.priority ?? ''}</Table.Cell>
						<Table.Cell class="text-right tabular-nums">{torrent.rdSeeders ?? ''}</Table.Cell>
						<Table.Cell class="text-right tabular-nums">
							{formatNumber(torrent.filesCount)}
						</Table.Cell>
						<Table.Cell class="text-right tabular-nums">
							{formatNumber(torrent.downloadsCount)}
						</Table.Cell>
						<Table.Cell class="text-right tabular-nums">{formatSize(torrent.rdSize)}</Table.Cell>
						<Table.Cell class="text-muted-foreground">{formatDateTime(torrent.added)}</Table.Cell>
						<Table.Cell class="min-w-56 whitespace-normal">
							<TorrentProgress {torrent} />
						</Table.Cell>
					</Table.Row>
				{/each}
			</Table.Body>
		</Table.Root>
	</div>
{:else}
	{const sortLabel = $derived(columns.find((column) => column.field === sort.field)?.label)}
	<div class="flex items-center gap-2 px-3">
		<Label class="mr-auto font-normal">
			{@render selectAll()}
			Select all
		</Label>
		<Select.Root
			type="single"
			value={sort.field}
			onValueChange={(field) => sortBy(field as TorrentSortField)}
		>
			<Select.Trigger size="sm" aria-label="Sort by: {sortLabel}">{sortLabel}</Select.Trigger>
			<Select.Content>
				{#each columns as column (column.field)}
					<Select.Item value={column.field} label={column.label}>{column.label}</Select.Item>
				{/each}
			</Select.Content>
		</Select.Root>
		<Button
			size="icon-sm"
			variant="outline"
			aria-label={sort.direction === 'asc'
				? 'Sorted ascending, sort descending'
				: 'Sorted descending, sort ascending'}
			onclick={() => sortBy(sort.field)}
		>
			{#if sort.direction === 'asc'}<ArrowUpIcon />{:else}<ArrowDownIcon />{/if}
		</Button>
	</div>
	<ul class="grid gap-2" aria-label="Torrents">
		{#each rows as torrent (torrent.torrentId)}
			<li
				class={cn(
					'flex gap-3 rounded-xl border p-3',
					selected.has(torrent.torrentId) && 'border-primary/50 bg-muted/50'
				)}
			>
				<Checkbox
					class="mt-0.5"
					aria-label="Select {torrent.rdName ?? torrent.hash}"
					checked={selected.has(torrent.torrentId)}
					onCheckedChange={(checked) => toggle(torrent.torrentId, checked)}
				/>
				<div class="grid min-w-0 flex-1 gap-2">
					<a
						href={resolve('/(app)/torrent/[id]', { id: torrent.torrentId })}
						class="text-sm font-medium break-all hover:underline"
					>
						{torrent.rdName ?? torrent.hash}
					</a>
					<TorrentProgress {torrent} />
					<p class="flex flex-wrap gap-x-3 text-xs text-muted-foreground">
						{#if torrent.category}<span>{torrent.category}</span>{/if}
						<span>{formatSize(torrent.rdSize)}</span>
						<span>
							{formatNumber(torrent.filesCount)}
							{torrent.filesCount === 1 ? 'file' : 'files'}
						</span>
						<span>
							{formatNumber(torrent.downloadsCount)}
							{torrent.downloadsCount === 1 ? 'download' : 'downloads'}
						</span>
						{#if torrent.rdSeeders != null}
							<span>
								{formatNumber(torrent.rdSeeders)}
								{torrent.rdSeeders === 1 ? 'seeder' : 'seeders'}
							</span>
						{/if}
					</p>
				</div>
			</li>
		{/each}
	</ul>
{/if}

{#if rows.length < visible.length}
	<ShowMore remaining={visible.length - rows.length} onMore={() => (rowLimit += ROW_BATCH)} />
{/if}

{#snippet selectAll(label?: string)}
	<Checkbox
		aria-label={label}
		checked={allVisibleSelected}
		indeterminate={selectedTorrents.length > 0 && !allVisibleSelected}
		onCheckedChange={toggleAll}
	/>
{/snippet}

<DeleteTorrentDialog
	bind:open={deleteOpen}
	torrentIds={targets.map((t) => t.torrentId)}
	onDeleted={deselectTargets}
/>

<ConfirmDialog
	bind:open={retryOpen}
	title={targets.length === 1 ? 'Retry torrent' : `Retry ${targets.length} torrents`}
	confirmLabel="Retry"
	errorTitle="Could not retry"
	action={retrySelected}
	onDone={deselectTargets}
>
	<p>
		This deletes the torrent data and every local download, then adds the original magnet link or
		torrent file to the debrid provider again.
	</p>
</ConfirmDialog>

<TorrentSettingsDialog bind:open={settingsOpen} torrents={targets} onSaved={deselectTargets} />
