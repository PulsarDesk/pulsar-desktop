<script lang="ts">
	// Shown while files are dragged over a window: all of it is the drop target.
	import Icon from '#lib/Icon.svelte';

	let { text, icon = 'download' }: { text: string; icon?: string } = $props();
</script>

<div class="dropcover" aria-hidden="true">
	<div class="dropcard"><Icon name={icon} size={30} />{text}</div>
</div>

<style>
	.dropcover {
		position: fixed;
		inset: 0;
		z-index: 50;
		display: grid;
		place-items: center;
		background: rgb(0 0 0 / 0.35);
		pointer-events: none;
		animation: fade 120ms var(--ease);
	}
	.dropcard {
		display: flex;
		flex-direction: column;
		align-items: center;
		gap: 12px;
		padding: 34px 48px;
		border: 2px dashed var(--accent);
		border-radius: var(--r-lg);
		background: var(--surface);
		color: var(--text);
		font-size: 17px;
		font-weight: 600;
		box-shadow: 0 20px 50px rgb(0 0 0 / 0.3);
	}
	@keyframes fade {
		from {
			opacity: 0;
		}
	}
</style>
