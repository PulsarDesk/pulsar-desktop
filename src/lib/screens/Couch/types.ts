/** A device as the couch screens show it. */
export type CouchDevice = {
	id: string;
	name: string;
	online: boolean;
	/** Its last desktop picture (or user/identity picture), '' = icon. */
	img: string;
	/** Built-in icon the user picked for it ('' = none). */
	icon: string;
	/** Games in its stored list, null = never fetched. */
	count: number | null;
};

/** A game on one device (continue playing, library rows). */
export type CouchGame = {
	key: string;
	target: string;
	/** '' = the whole screen. */
	gameId: string;
	title: string;
	deviceName: string;
	img: string;
	online: boolean;
	/** Last played (recents); 0 elsewhere. */
	at: number;
	/** Total time played (ms), when known. */
	playMs?: number;
	/** Corner tag ("Continue", "Running"). */
	badge?: string;
};
