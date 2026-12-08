// What the user is driving the UI with right now — the couch shows that device's buttons
// (Steam Big Picture style): keyboard keys, or a pad's (Xbox letters / PlayStation symbols,
// decided by the caller from the connected pad's kind). 'none' = nothing pressed yet: the
// caller falls back to "a pad is connected → pad".
export const inputSource = $state<{ kind: 'none' | 'kbd' | 'pad' }>({ kind: 'none' });

export function noteInput(kind: 'kbd' | 'pad') {
	if (inputSource.kind !== kind) inputSource.kind = kind;
}
