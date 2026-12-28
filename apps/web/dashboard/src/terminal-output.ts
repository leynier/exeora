/**
 * How terminal output gets from the socket to the screen, within a limit.
 *
 * A page that nobody sees draws about once a second, while the shell goes on at
 * its own speed. xterm keeps what waits to be drawn and throws new output away
 * once that is too much, which would be the end of it. So past a limit the page
 * keeps the end itself, and hands it over once the screen has caught up.
 */

/** What may wait inside xterm, which gives up at 50 MB. */
export const WAITING_LIMIT = 16 * 1024 * 1024;

/**
 * The same on a page that nobody sees. All of it is drawn before the end is
 * there, once somebody does, and that takes a second for a few megabytes.
 */
export const HIDDEN_LIMIT = 2 * 1024 * 1024;

/** What is kept of the rest: more than the lines that can be scrolled back. */
export const KEPT_LIMIT = 2 * 1024 * 1024;

export interface Screen {
  write(data: Uint8Array, drawn: () => void): void;
}

export class TerminalOutput {
  readonly #screen: Screen;
  readonly #isHidden: () => boolean;
  readonly #onDrawn: (position: number) => void;
  readonly #onMissed: () => void;
  #waiting = 0;
  #kept: Array<{ data: Uint8Array; position: number | undefined }> = [];
  #keptBytes = 0;
  #missed = 0;
  /** Whether output is missing in front of what is kept. */
  #torn = false;

  /**
   * `onDrawn` gets the position of each numbered output once it is drawn.
   * `onMissed` is called once the end is drawn after output that was not.
   */
  constructor(
    screen: Screen,
    isHidden: () => boolean,
    onDrawn: (position: number) => void,
    onMissed: () => void = () => {},
  ) {
    this.#screen = screen;
    this.#isHidden = isHidden;
    this.#onDrawn = onDrawn;
    this.#onMissed = onMissed;
  }

  show(output: Uint8Array | string, position?: number): void {
    const data = typeof output === "string" ? new TextEncoder().encode(output) : output;
    const limit = this.#isHidden() ? HIDDEN_LIMIT : WAITING_LIMIT;
    if (this.#kept.length === 0 && this.#waiting + data.length <= limit) {
      this.#draw(data, position);
      return;
    }
    this.#kept.push({ data, position });
    this.#keptBytes += data.length;
    while (this.#keptBytes > KEPT_LIMIT && this.#kept.length > 1) {
      const size = this.#kept.shift()?.data.length ?? 0;
      this.#keptBytes -= size;
      this.#missed += size;
    }
  }

  /** Some output never got here: `onMissed` follows once what did is drawn. */
  missed(): void {
    if (this.#kept.length > 0) this.#torn = true;
    else this.#screen.write(new Uint8Array(), this.#onMissed);
  }

  #draw(data: Uint8Array, position: number | undefined): void {
    this.#waiting += data.length;
    this.#screen.write(data, () => {
      this.#waiting -= data.length;
      if (position !== undefined) this.#onDrawn(position);
      if (this.#waiting === 0) this.#goOn();
    });
  }

  /** The screen has caught up: it gets the end, and is told what is not there. */
  #goOn(): void {
    const kept = this.#kept;
    const missed = this.#missed;
    this.#kept = [];
    this.#keptBytes = 0;
    this.#missed = 0;
    const torn = this.#torn || missed > 0;
    this.#torn = false;
    if (missed > 0) this.show(missedNotice(missed));
    for (const { data, position } of kept) this.show(data, position);
    if (torn) this.missed();
  }
}

/** The same words as the relay's, for the same thing. */
function missedNotice(bytes: number): string {
  const size =
    bytes < 1_000_000 ? `${Math.ceil(bytes / 1000)} kB` : `${(bytes / 1e6).toFixed(1)} MB`;
  // CAN ends an escape sequence the missing output may have left open.
  return `\x18\x1b[0m\r\n\x1b[90m[${size} of output not shown: it came faster than this page could draw it]\x1b[0m\r\n`;
}
