<script lang="ts">
	import logo from '#lib/assets/logo.svg';
	import { auth, errorMessage, settings } from '#lib/api/index.js';
	import ThemeToggle from '#lib/components/theme-toggle.svelte';
	import type { Profile } from '#lib/api/types.js';
	import PremiumStatus from '#lib/components/premium-status.svelte';
	import SpeedLimit from '#lib/components/speed-limit.svelte';
	import UpdateNotice from '#lib/components/update-notice.svelte';
	import { buttonVariants } from '#lib/components/ui/button/index.js';
	import * as DropdownMenu from '#lib/components/ui/dropdown-menu/index.js';
	import { cn } from '#lib/utils.js';
	import { goto } from '$app/navigation';
	import { resolve } from '$app/paths';
	import { page } from '$app/state';
	import CircleUserIcon from '@lucide/svelte/icons/circle-user';
	import ListIcon from '@lucide/svelte/icons/list';
	import MenuIcon from '@lucide/svelte/icons/menu';
	import PlusIcon from '@lucide/svelte/icons/plus';
	import SettingsIcon from '@lucide/svelte/icons/settings';
	import { onMount } from 'svelte';

	/** Primary navigation; `routes` are the route ids that mark the link as current. */
	const links = [
		{
			href: resolve(''),
			routes: ['/(app)', '/(app)/torrent/[id]'],
			label: 'Torrents',
			icon: ListIcon
		},
		{ href: resolve('add'), routes: ['/(app)/add'], label: 'Add torrent', icon: PlusIcon },
		{
			href: resolve('settings'),
			routes: ['/(app)/settings'],
			label: 'Settings',
			icon: SettingsIcon
		}
	];

	let version = $state<string | null>(null);
	let logoutError = $state<string | null>(null);
	let profile = $state<Profile | null>(null);

	function isActive(link: (typeof links)[number]) {
		return link.routes.includes(page.route.id ?? '');
	}

	async function logout() {
		logoutError = null;

		try {
			await auth.logout();
			await goto(resolve('login'));
		} catch (error) {
			logoutError = errorMessage(error);
		}
	}

	onMount(() => {
		settings
			.version()
			.then((result) => (version = result?.version ?? null))
			.catch(() => (version = null));
		settings
			.profile()
			.then((result) => (profile = result))
			.catch(() => (profile = null));
	});
</script>

<header class="sticky top-0 z-40 border-b bg-background/80 backdrop-blur">
	<nav class="mx-auto flex h-14 max-w-7xl items-center gap-2 px-4">
		<a href={resolve('')} class="mr-2 flex items-center gap-2 font-semibold">
			<img src={logo} alt="" class="size-7" />
			<span class="sr-only sm:not-sr-only">RD Client</span>
		</a>

		<div class="hidden items-center gap-1 md:flex">
			{#each links as link (link.href)}
				<a
					href={link.href}
					class={cn(
						buttonVariants({ variant: 'ghost', size: 'sm' }),
						isActive(link) && 'bg-accent text-accent-foreground'
					)}
					aria-current={isActive(link) ? 'page' : undefined}
				>
					<link.icon />
					{link.label}
				</a>
			{/each}
		</div>

		<div class="ml-auto flex items-center gap-1">
			{#if profile}<PremiumStatus {profile} />{/if}
			<SpeedLimit />
			<ThemeToggle />

			<DropdownMenu.Root>
				<DropdownMenu.Trigger
					class={buttonVariants({ variant: 'ghost', size: 'icon' })}
					aria-label="Account"
					title="Account"
				>
					<CircleUserIcon />
				</DropdownMenu.Trigger>
				<DropdownMenu.Content align="end" class="min-w-44">
					<DropdownMenu.Item onSelect={() => goto(resolve('profile'))}>Profile</DropdownMenu.Item>
					<DropdownMenu.Item onSelect={logout}>Log out</DropdownMenu.Item>
					<DropdownMenu.Separator />
					<DropdownMenu.Item>
						{#snippet child({ props })}
							<a
								{...props}
								href="https://github.com/pahorema/rd-client-rs"
								target="_blank"
								rel="noopener noreferrer"
							>
								Version {version ?? '…'}
							</a>
						{/snippet}
					</DropdownMenu.Item>
				</DropdownMenu.Content>
			</DropdownMenu.Root>

			<DropdownMenu.Root>
				<DropdownMenu.Trigger
					class={cn(buttonVariants({ variant: 'ghost', size: 'icon' }), 'md:hidden')}
					aria-label="Menu"
				>
					<MenuIcon />
				</DropdownMenu.Trigger>
				<DropdownMenu.Content align="end" class="min-w-44">
					{#each links as link (link.href)}
						<DropdownMenu.Item onSelect={() => goto(link.href)}>
							<link.icon />
							{link.label}
						</DropdownMenu.Item>
					{/each}
				</DropdownMenu.Content>
			</DropdownMenu.Root>
		</div>
	</nav>
	{#if logoutError}
		<p class="mx-auto max-w-7xl px-4 pb-2 text-sm text-destructive">
			Could not log out: {logoutError}
		</p>
	{/if}
</header>

{#if profile && page.route.id !== '/(app)/profile'}
	<div class="mx-auto w-full max-w-7xl px-4 pt-4 empty:hidden">
		<UpdateNotice {profile} />
	</div>
{/if}
