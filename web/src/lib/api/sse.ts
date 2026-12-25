// A parser for text/event-stream bodies. EventSource cannot send the
// Authorization header the task stream needs, so the stream is read with
// fetch and its text is split into events here.

export interface SseEvent {
	/** `message` when the event has no `event:` line, as in EventSource. */
	event: string;
	data: string;
}

/**
 * Turns chunks of an event stream into whole events. A chunk may end in the
 * middle of a line or an event, so the unfinished part waits for the next one.
 */
export class SseParser {
	#buffer = '';
	#event = '';
	#data: string[] = [];
	#skipLeadingLf = false;

	push(chunk: string): SseEvent[] {
		if (chunk.length === 0) return [];
		if (this.#skipLeadingLf) {
			this.#skipLeadingLf = false;
			if (chunk[0] === '\n') chunk = chunk.slice(1);
		}
		this.#buffer += chunk;
		const events: SseEvent[] = [];
		let end: number;
		while ((end = this.#lineEnd()) >= 0) {
			const line = this.#buffer.slice(0, end);
			const isCr = this.#buffer[end] === '\r';
			// A CRLF pair is one line break, so skip both characters. For a CR
			// at the end of a chunk, terminate the line now and ignore a leading
			// LF in the next chunk so CR-delimited streams flush at EOF.
			const isCrlf = isCr && this.#buffer[end + 1] === '\n';
			if (isCr && end === this.#buffer.length - 1) this.#skipLeadingLf = true;
			this.#buffer = this.#buffer.slice(end + (isCrlf ? 2 : 1));
			const event = this.#line(line);
			if (event) events.push(event);
		}
		return events;
	}

	#lineEnd(): number {
		const match = /\r\n|\r|\n/.exec(this.#buffer);
		return match ? match.index : -1;
	}

	#line(line: string): SseEvent | null {
		if (line === '') return this.#dispatch();
		// Comment lines such as `: ping` only keep proxies from closing the stream.
		if (line.startsWith(':')) return null;
		const colon = line.indexOf(':');
		const field = colon < 0 ? line : line.slice(0, colon);
		let value = colon < 0 ? '' : line.slice(colon + 1);
		if (value.startsWith(' ')) value = value.slice(1);
		if (field === 'event') this.#event = value;
		else if (field === 'data') this.#data.push(value);
		return null;
	}

	#dispatch(): SseEvent | null {
		const event = this.#data.length > 0 ? { event: this.#event || 'message', data: this.#data.join('\n') } : null;
		this.#event = '';
		this.#data = [];
		return event;
	}
}
