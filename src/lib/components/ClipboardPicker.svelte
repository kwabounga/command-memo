<script lang="ts">
    // Picker du presse-papier partagé : liste les entrées poussées depuis les
    // autres postes (dossier SMB commun), clic/Entrée = copie locale + masque.
    import {onMount, onDestroy, tick} from "svelte";
    import {invoke} from "@tauri-apps/api/core";
    import {readText, writeText} from "@tauri-apps/plugin-clipboard-manager";
    import {Button, Input, InputGroup} from "@sveltestrap/sveltestrap";
    import type {ShareEntry, ShareList} from "$lib/types";

    /** Incrémenté par la page à chaque nouvelle demande de picker → recharge. */
    export let reloadKey = 0;
    /** Ferme le picker (et masque la fenêtre si `hide`). */
    export let onClose: (hide: boolean) => void = () => {};

    let entries: ShareEntry[] = [];
    let unreadable = 0;
    let error = "";
    let loading = false;
    let search = "";
    let selected = 0;
    let searchInput: HTMLInputElement | null = null;
    let listEl: HTMLElement | null = null;
    let now = Date.now();

    $: needle = search.trim().toLowerCase();
    $: filtered = needle
        ? entries.filter(e => e.text.toLowerCase().includes(needle) || e.host.toLowerCase().includes(needle))
        : entries;
    $: if (selected >= filtered.length) selected = Math.max(0, filtered.length - 1);
    $: reloadKey, load();

    async function load() {
        loading = true;
        error = "";
        now = Date.now();
        try {
            const res = await invoke<ShareList>("share_list");
            entries = res.entries;
            unreadable = res.unreadable;
            selected = 0;
        } catch (e) {
            error = String(e);
            entries = [];
            unreadable = 0;
        } finally {
            loading = false;
        }
        await tick();
        searchInput?.focus();
        searchInput?.select();
    }

    async function pick(entry: ShareEntry | undefined) {
        if (!entry) return;
        await writeText(entry.text);
        onClose(true);
    }

    async function remove(entry: ShareEntry | undefined) {
        if (!entry) return;
        try {
            await invoke("share_delete", {id: entry.id});
            entries = entries.filter(e => e.id !== entry.id);
        } catch (e) {
            error = String(e);
        }
    }

    let pushing = false;
    async function pushLocal() {
        pushing = true;
        try {
            const text = await readText();
            if (!text) {
                error = "Presse-papier vide";
                return;
            }
            await invoke("share_push", {text});
            await load();
        } catch (e) {
            error = String(e);
        } finally {
            pushing = false;
        }
    }

    function scrollToSelected() {
        tick().then(() => {
            listEl?.querySelector(".clip-item.active")?.scrollIntoView({block: "nearest"});
        });
    }

    function handleKeydown(e: KeyboardEvent) {
        switch (e.key) {
            case "Escape":
                e.preventDefault();
                onClose(true);
                break;
            case "ArrowDown":
                e.preventDefault();
                selected = Math.min(selected + 1, filtered.length - 1);
                scrollToSelected();
                break;
            case "ArrowUp":
                e.preventDefault();
                selected = Math.max(selected - 1, 0);
                scrollToSelected();
                break;
            case "Enter":
                e.preventDefault();
                pick(filtered[selected]);
                break;
            case "Delete": {
                // Dans le champ de recherche, Suppr garde son rôle d'édition
                // sauf quand le curseur est en fin de texte (où il ne ferait rien).
                const t = e.target as HTMLInputElement;
                const editing = t?.tagName === "INPUT"
                    && (t.selectionStart !== t.selectionEnd || (t.selectionEnd ?? 0) < t.value.length);
                if (editing) return;
                e.preventDefault();
                remove(filtered[selected]);
                break;
            }
        }
    }

    const rtf = new Intl.RelativeTimeFormat("fr", {numeric: "auto"});
    function relative(ts: number): string {
        const s = Math.round((ts - now) / 1000);
        const abs = Math.abs(s);
        if (abs < 60) return rtf.format(s, "second");
        if (abs < 3600) return rtf.format(Math.round(s / 60), "minute");
        if (abs < 86400) return rtf.format(Math.round(s / 3600), "hour");
        return rtf.format(Math.round(s / 86400), "day");
    }

    function preview(text: string): string {
        return text.length > 400 ? text.slice(0, 400) + "…" : text;
    }

    onMount(() => window.addEventListener("keydown", handleKeydown));
    onDestroy(() => window.removeEventListener("keydown", handleKeydown));
</script>

<div class="clip-backdrop" on:click|self={() => onClose(true)} role="presentation">
    <div class="clip-panel" data-bs-theme="dark">
        <div class="clip-header">
            <InputGroup size="sm">
                <span class="input-group-text">📋</span>
                <input class="form-control" placeholder="Rechercher dans le presse-papier partagé"
                       bind:this={searchInput} bind:value={search}/>
                <Button color="secondary" size="sm" title="Envoyer le presse-papier local sur le partage"
                        disabled={pushing} on:click={pushLocal}>⬆ Envoyer</Button>
                <Button color="secondary" size="sm" title="Recharger" disabled={loading} on:click={load}>⟳</Button>
            </InputGroup>
        </div>

        {#if error}
            <div class="clip-msg error">
                {error}
                {#if error.startsWith("Partage inaccessible")}
                    <br><small>Le dossier partagé est-il monté ? (chemin : <code>clipboard_share_path</code> dans config.json)</small>
                {/if}
            </div>
        {/if}
        {#if !error && !loading && entries.length === 0 && unreadable > 0}
            <div class="clip-msg error">
                {unreadable} entrée(s) présente(s) mais aucune lisible : la passphrase
                (<code>clipboard_passphrase</code>) est-elle la même sur tous les postes ?
            </div>
        {:else if unreadable > 0}
            <div class="clip-msg warn">{unreadable} entrée(s) illisible(s) ignorée(s).</div>
        {/if}

        <ul class="clip-list" bind:this={listEl}>
            {#each filtered as entry, i (entry.id)}
                <li class="clip-item" class:active={i === selected}
                    on:click={() => pick(entry)} on:mousemove={() => selected = i}
                    role="option" aria-selected={i === selected} tabindex="-1"
                    on:keydown={() => {}}>
                    <pre class="clip-text">{preview(entry.text)}</pre>
                    <div class="clip-meta">
                        <span>{entry.host}</span>
                        <span title={new Date(entry.ts).toLocaleString("fr")}>{relative(entry.ts)}</span>
                        <span>{entry.text.length} car.</span>
                        <button class="clip-delete" title="Supprimer (Suppr)"
                                on:click|stopPropagation={() => remove(entry)}>✕</button>
                    </div>
                </li>
            {:else}
                {#if !loading && !error && unreadable === 0}
                    <li class="clip-msg">{needle ? "Aucun résultat" : "Aucune entrée sur le partage"}</li>
                {/if}
            {/each}
        </ul>

        <div class="clip-footer">
            ↑↓ naviguer · Entrée copier · Suppr supprimer · Échap fermer
        </div>
    </div>
</div>

<style>
    .clip-backdrop {
        position: fixed;
        inset: 0;
        z-index: 1050;
        display: flex;
        justify-content: center;
        align-items: flex-start;
        padding-top: 12vh;
        background: rgba(0, 0, 0, 0.35);
    }
    .clip-panel {
        width: min(720px, 92vw);
        max-height: 70vh;
        display: flex;
        flex-direction: column;
        background: #1e1f22;
        color: #e6e6e6;
        border: 1px solid #3a3b3f;
        border-radius: 8px;
        box-shadow: 0 10px 40px rgba(0, 0, 0, 0.6);
        overflow: hidden;
    }
    .clip-header {
        padding: 8px;
        border-bottom: 1px solid #3a3b3f;
    }
    .clip-list {
        list-style: none;
        margin: 0;
        padding: 4px;
        overflow-y: auto;
        flex: 1;
    }
    .clip-item {
        padding: 6px 8px;
        border-radius: 5px;
        cursor: pointer;
    }
    .clip-item.active {
        background: #2f4f7a;
    }
    .clip-text {
        margin: 0;
        font-size: 0.82rem;
        white-space: pre-wrap;
        word-break: break-all;
        color: inherit;
        display: -webkit-box;
        -webkit-line-clamp: 3;
        line-clamp: 3;
        -webkit-box-orient: vertical;
        overflow: hidden;
    }
    .clip-meta {
        display: flex;
        gap: 12px;
        align-items: center;
        font-size: 0.72rem;
        color: #9aa0a6;
        margin-top: 2px;
    }
    .clip-delete {
        margin-left: auto;
        background: none;
        border: none;
        color: #9aa0a6;
        padding: 0 4px;
    }
    .clip-delete:hover {
        color: #ff6b6b;
    }
    .clip-msg {
        padding: 8px 12px;
        font-size: 0.85rem;
        color: #9aa0a6;
    }
    .clip-msg.error {
        color: #ff8a80;
    }
    .clip-msg.warn {
        color: #ffd180;
    }
    .clip-footer {
        padding: 4px 10px;
        font-size: 0.7rem;
        color: #7d8288;
        border-top: 1px solid #3a3b3f;
    }
</style>
