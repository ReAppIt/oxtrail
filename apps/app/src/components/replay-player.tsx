import { Button } from "@oxtrail/ui/components/button";
import { Checkbox } from "@oxtrail/ui/components/checkbox";
import { Label } from "@oxtrail/ui/components/label";
import { NativeSelect, NativeSelectOption } from "@oxtrail/ui/components/native-select";
import { PauseIcon, PlayIcon } from "lucide-react";
import type { Replayer, eventWithTime } from "posthog-js/dist/rrweb";
import { useEffect, useRef, useState } from "react";

const SPEEDS = [1, 2, 4, 8] as const;

/** `m:ss` of a duration in milliseconds. */
export function clock(ms: number) {
  const seconds = Math.max(0, Math.floor(ms / 1000));
  return `${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, "0")}`;
}

/** Plays a recording with rrweb, scaled to fit; `seekTo` jumps when it changes. */
export function ReplayPlayer({
  events,
  seekTo,
}: {
  events: eventWithTime[];
  seekTo?: { at: number };
}) {
  const stage = useRef<HTMLDivElement>(null);
  const screen = useRef<HTMLDivElement>(null);
  const [player, setPlayer] = useState<Replayer>();
  const [playing, setPlaying] = useState(false);
  const [time, setTime] = useState(0);
  const [total, setTotal] = useState(0);
  const [speed, setSpeed] = useState<(typeof SPEEDS)[number]>(1);
  const [skip, setSkip] = useState(true);

  useEffect(() => {
    let replayer: Replayer | undefined;
    let cancelled = false;
    const fit = () => {
      if (!replayer || !stage.current || !screen.current) return;
      const width = Number(replayer.iframe.width) || 1;
      const height = Number(replayer.iframe.height) || 1;
      const scale = Math.min(stage.current.clientWidth / width, 640 / height, 1);
      replayer.wrapper.style.transform = `scale(${scale})`;
      replayer.wrapper.style.transformOrigin = "top left";
      screen.current.style.height = `${height * scale}px`;
      screen.current.style.width = `${width * scale}px`;
    };
    void import("posthog-js/dist/rrweb").then(({ Replayer }) => {
      if (cancelled || !screen.current) return;
      replayer = new Replayer(events, {
        root: screen.current,
        skipInactive: true,
        showWarning: false,
        mouseTail: false,
      });
      replayer.on("resize", fit);
      replayer.on("finish", () => setPlaying(false));
      replayer.pause(0);
      fit();
      setTotal(replayer.getMetaData().totalTime);
      setTime(0);
      setPlayer(replayer);
    });
    const observer = new ResizeObserver(fit);
    if (stage.current) observer.observe(stage.current);
    return () => {
      cancelled = true;
      observer.disconnect();
      replayer?.destroy();
    };
  }, [events]);

  useEffect(() => {
    if (!player || !playing) return;
    const timer = window.setInterval(() => setTime(player.getCurrentTime()), 200);
    return () => window.clearInterval(timer);
  }, [player, playing]);

  useEffect(() => {
    if (!player || seekTo === undefined) return;
    const at = Math.min(Math.max(seekTo.at, 0), total);
    player.pause(at);
    setPlaying(false);
    setTime(at);
  }, [player, seekTo, total]);

  function toggle() {
    if (!player) return;
    if (playing) {
      player.pause();
      setTime(player.getCurrentTime());
      setPlaying(false);
    } else {
      player.play(time >= total ? 0 : time);
      setPlaying(true);
    }
  }

  function seek(at: number) {
    if (!player) return;
    if (playing) player.play(at);
    else player.pause(at);
    setTime(at);
  }

  return (
    <div className="grid min-w-0 gap-3">
      <div ref={stage} className="w-full min-w-0">
        <div
          ref={screen}
          role="img"
          aria-label="Recording"
          className="replay-screen overflow-hidden rounded-lg border bg-muted"
        />
      </div>
      <div className="flex flex-wrap items-center gap-3">
        <Button
          variant="outline"
          size="icon"
          onClick={toggle}
          disabled={!player}
          aria-label={playing ? "Pause" : "Play"}
        >
          {playing ? <PauseIcon aria-hidden /> : <PlayIcon aria-hidden />}
        </Button>
        <input
          type="range"
          min={0}
          max={total}
          step={100}
          value={Math.min(time, total)}
          onChange={(change) => seek(Number(change.target.value))}
          aria-label="Position"
          aria-valuetext={`${clock(time)} of ${clock(total)}`}
          disabled={!player}
          className="min-w-40 flex-1 accent-primary"
        />
        <span className="text-sm text-muted-foreground tabular-nums">
          {clock(time)} / {clock(total)}
        </span>
        <div className="flex items-center gap-2">
          <Label htmlFor="replay-speed" className="sr-only">
            Speed
          </Label>
          <NativeSelect
            id="replay-speed"
            value={String(speed)}
            onChange={(change) => {
              const next = SPEEDS.find((value) => String(value) === change.target.value) ?? 1;
              setSpeed(next);
              player?.setConfig({ speed: next });
            }}
            className="w-20"
          >
            {SPEEDS.map((value) => (
              <NativeSelectOption key={value} value={String(value)}>
                {value}×
              </NativeSelectOption>
            ))}
          </NativeSelect>
        </div>
        <div className="flex items-center gap-2">
          <Checkbox
            id="replay-skip"
            checked={skip}
            onCheckedChange={(checked) => {
              setSkip(checked);
              player?.setConfig({ skipInactive: checked });
            }}
          />
          <Label htmlFor="replay-skip">Skip inactivity</Label>
        </div>
      </div>
    </div>
  );
}
