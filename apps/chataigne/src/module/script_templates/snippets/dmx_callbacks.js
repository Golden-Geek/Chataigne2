function dmxFrameReceived(universe, channels, metadata) {
	// sources identifies the bounded contributors; stale means the last look is held.
	// sequence/priority can be null for merged input. priorities carries sACN slot priorities.
	// USB input reports universe 1 and has no network sources, sequence or priority.
	void universe;
	void channels;
	void metadata;
}
