"""Drives the plugin binary the way the Jarvis core 0.10.28 does (framed JSON on stdin / stdout): as the core's music
player (RPC `music` and `volume`, docs/PLUGINS.md 5.6b of YaJarvis) and with the plugin's own quick phrases
(`command`). Runs the host build of the plugin in Docker with a fake aplay, so no speaker is needed; SoundCloud
itself is real. Usage: python -I scripts/protocol_test.py"""
import json
import os
import struct
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.stdout.reconfigure(encoding="utf-8")


def frame(value) -> bytes:
    body = json.dumps(value, ensure_ascii=False).encode("utf-8")
    return struct.pack("<I", len(body)) + body


class Plugin:
    def __init__(self, log_name="protocol-test.log"):
        (ROOT / "dist").mkdir(exist_ok=True)
        # Alice's log as the plugin finds it on the speaker; the test writes her lines into it.
        self.maind = ROOT / "dist" / "fake-maind.log"
        self.maind.write_text("", encoding="utf-8")
        self.mediad = ROOT / "dist" / "fake-mediad.log"
        self.mediad.write_text("", encoding="utf-8")
        cmd = [
            "docker", "run", "--rm", "-i", "-e", "SC_DEBUG=1",
            "-v", f"{ROOT}:/src", "-v", "yjsc-cargo:/cargo", "-v", "yjsc-target-host:/target",
            "-v", f"{ROOT / 'scripts' / 'fake-aplay.sh'}:/usr/bin/aplay:ro",
            "-v", f"{self.maind}:/data/quasar/daemons_logs/maind.log",
            "-v", f"{self.mediad}:/data/quasar/daemons_logs/mediad.log",
            "-w", "/src/dist", "yajarvis-sc-build",
            "sh", "-c", "cd /src && cargo build -q --bin soundcloud && cd /src/dist && exec /target/debug/soundcloud",
        ]
        self.log_path = ROOT / log_name
        self.log = open(self.log_path, "wb")
        self.proc = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=self.log, env={**os.environ, "MSYS_NO_PATHCONV": "1"})

    def send(self, value):
        self.proc.stdin.write(frame(value))
        self.proc.stdin.flush()

    def read(self):
        head = self.proc.stdout.read(4)
        if len(head) < 4:
            raise EOFError("the plugin closed its output")
        (size,) = struct.unpack("<I", head)
        return json.loads(self.proc.stdout.read(size))

    def call(self, method, params=None):
        started = time.time()
        self.send({"method": method, "params": params})
        reply = self.read()
        return reply, time.time() - started

    def music(self, op, **args):
        """The core's music player: {"result": {...}} or {"error": "..."}."""
        reply, secs = self.call("music", {"op": op, "args": args or None})
        return reply, secs

    def say(self, phrase):
        """The answer to a quick phrase: a string, or {handled, answer, state} when the plugin's music is on (the
        core 0.10.29+ follows that state at once). The answer only; the last state is kept in `said_state`."""
        reply, secs = self.call("command", phrase)
        result = reply.get("result")
        self.said_state = None
        if isinstance(result, dict):
            self.said_state = result.get("state")
            result = result.get("answer") if result.get("handled") else None
        return result, secs

    def alice(self, *lines):
        """Lines as Alice writes them to maind.log (taken from the speaker, 02.12)."""
        with open(self.maind, "a", encoding="utf-8") as f:
            for line in lines:
                f.write(line + "\n")

    def init(self, **settings):
        self.send({"method": "init", "params": {"api": 1, "settings": {"proxy": "", "originals": "да", "volume": 100, **settings}, "info": {"model": "midi"}}})
        return self.read()

    def shutdown(self):
        """Ends the plugin the way the core does; its log as text."""
        self.send({"method": "shutdown"})
        time.sleep(1)
        self.proc.stdin.close()
        self.proc.wait(timeout=30)
        self.log.close()
        return self.log_path.read_text(encoding="utf-8", errors="replace")

    def alice_media(self, *lines):
        """Lines as Alice's media player writes them to mediad.log."""
        with open(self.mediad, "a", encoding="utf-8") as f:
            for line in lines:
                f.write(line + "\n")


def check(ok, what):
    print(("ok   " if ok else "FAIL ") + what)
    if not ok:
        check.failed += 1


check.failed = 0


def eventually(cond, secs=20, step=0.5):
    """`cond()` until it is true or `secs` pass: SoundCloud answers in half a second or in eight, a fixed pause fails
    on a slow evening. The last value of `cond()`."""
    end = time.time() + secs
    while True:
        value = cond()
        if value or time.time() > end:
            return value
        time.sleep(step)


def status_of(p):
    """What the plugin says to «что сейчас играет» while it plays."""
    answer, _ = p.say("саундклауд что играет")
    return answer or ""


def started(p, reply, secs, what, asked=None):
    """The core's request to play: answered within its 1.5 s and the way, with the track, or with what was asked for
    while the search goes on (0.0.33: the core serves the plugin's calls one at a time); then the music plays."""
    res = reply.get("result", {})
    value = res.get("value") if isinstance(res.get("value"), dict) else {}
    early = value.get("ID") == ""
    print(f"     {what} -> {value.get('Title')!r}{' (answered before the search was done)' if early else ''} in {secs:.1f} s")
    check(secs < 3 and res.get("state", {}).get("active") is True, f"{what}: answered in {secs:.1f} s, the source active")
    if early:
        check(asked is None or value.get("Title") == asked, f"{what}: the early answer names what was asked for")
    else:
        check(value.get("ID", "").startswith("sc:") and res["state"]["playing"] is True, f"{what}: the track and a playing state")
    check(eventually(lambda: p.music("state")[0]["result"]["state"]["playing"], secs=40), f"{what}: plays")
    return value


KEPT = ROOT / "dist" / "queue.json"
RADIO_OFF = ROOT / "dist" / "radio-off"


def radio_shown(p):
    """What the panel's «Радио» shows: the snapshot's `radio`."""
    return p.music("snapshot")[0]["result"]["value"].get("radio")


def main():
    # The queue kept by an earlier run would make «продолжи» the plugin's from the start; the radio is on by default.
    KEPT.unlink(missing_ok=True)
    RADIO_OFF.unlink(missing_ok=True)
    p = Plugin()
    hello = p.init()
    tools = hello["result"]["tools"]
    check(tools == [], f"no tools of its own (the core gives play_music / music_control): {tools}")

    # A plugin that has not been used yet takes nothing without the service's name, nor talk about the service.
    for phrase in ("включи свет", "включи тбили", "пауза", "дальше", "который час", "что такое саундклауд", "сделай саундклауд погромче"):
        answer, _ = p.say(phrase)
        check(answer is None, f"not ours before the plugin is used: {phrase!r}")

    answer, _ = p.say("саундклауд тест")
    check(answer.startswith("Rust-плагин SoundCloud на связи.") and "Версия" in answer, f"the test phrase: {answer!r}")
    answer, _ = p.say("саунд клауд тест")
    check(answer.startswith("Rust-плагин SoundCloud на связи."), "the test phrase as the recognizer splits it")
    # The test phrase is a use of the plugin: a bare «включи X» right after it is SoundCloud (heard on the speaker 02.12).
    answer, _ = p.say("включи тбили")
    check(answer is not None and (answer.startswith("Включаю") or answer.startswith("Ищу в SoundCloud:")), f"«включи тбили» right after the test phrase is ours: {answer!r}")
    time.sleep(2)
    p.music("stop")

    # --- The core's music player.
    check(eventually(lambda: p.music("state")[0]["result"]["state"]["active"] is False), "idle: the source is not active (the core stops asking)")

    reply, secs = p.music("play", query="тбили")
    started(p, reply, secs, "music play «тбили»", asked="тбили")

    eventually(lambda: p.music("state")[0]["result"]["state"]["pos"] > 0)
    reply, _ = p.music("state")
    st = reply["result"]["state"]
    print(f"     state -> {st}")
    check(st["playing"] is True and st["cur"]["Title"] and st["pos"] > 0, "state: playing, with the track and a position")
    reply, _ = p.music("snapshot")
    snap = reply["result"]["value"]
    print(f"     snapshot -> source={snap['source']} track={snap['track']['Title']!r} queue={snap['queue']} next={len(snap['next'])} dur={snap['dur']}")
    check(snap["source"] == "soundcloud" and snap["source_name"] == "SoundCloud" and snap["queue"] > 1 and snap["next"],
          "snapshot for the web player: the source, the track and what comes next")

    # The panel's «Радио» (core 0.10.33): shown only to a source whose snapshot says yes or no in `radio`; the plugin
    # keeps the owner's choice on disk.
    check(snap.get("radio") is True, "snapshot: the radio is on (the panel shows its «Радио» lit)")
    reply, _ = p.music("radio", on=False)
    check(reply.get("result", {}).get("value") is False and radio_shown(p) is False and RADIO_OFF.exists(),
          "«Радио» off: for the queue playing, and kept on disk")
    # Another query: «тбили» again would be the quick phrase's music taken over, not a new queue.
    reply, secs = p.music("play", query="кино")
    started(p, reply, secs, "music play «кино» with the radio off", asked="кино")
    check(radio_shown(p) is False, "a queue started with the radio off does not go on by itself")
    reply, _ = p.music("radio", on=True)
    check(reply.get("result", {}).get("value") is True and radio_shown(p) is True and not RADIO_OFF.exists(),
          "«Радио» on again: for the queue playing too")

    reply, _ = p.music("pause")
    check(reply["result"]["value"] is True and reply["result"]["state"]["paused"] is True, "pause")
    time.sleep(1.5)
    s1 = p.music("state")[0]["result"]["state"]["pos"]
    time.sleep(2)
    s2 = p.music("state")[0]["result"]["state"]["pos"]
    check(s1 == s2, f"the position stands still while paused ({s1} / {s2})")
    reply, _ = p.music("resume")
    check(reply["result"]["value"] is True and reply["result"]["state"]["playing"] is True, "resume")
    # YaJarvis 0.10.29 sends one press of the button twice (a pause and a resume at once): the press is the plugin's,
    # seen once in Alice's log; the core's toggles around it are left undone.
    time.sleep(1.5)
    p.alice("[1597:1626] [2026-12-03 13:11:52.341] [info] [buttons_actions.cpp:298] Toggle play/pause")
    first, _ = p.music("pause")
    second, _ = p.music("resume")
    check(first["result"]["value"] is False and second["result"]["value"] is False, "the core's pause and resume for one press are left undone")
    check(eventually(lambda: p.music("state")[0]["result"]["state"]["paused"] is True, secs=5), "the press itself pauses the music, once")
    time.sleep(2.5)
    reply, _ = p.music("resume")
    check(reply["result"]["state"]["playing"] is True, "a resume from the core with no press near (said, or from the panel) is done")

    reply, _ = p.call("volume", {"v": 0.18})
    check(reply.get("result", "x") is None, "volume 0.18 (the core's ducking) is accepted")
    p.call("volume", {"v": 0.95})
    # YaJarvis 0.10.35: 0.95 × «Громкость музыки» (50 % by default) when quiet, min(0.22 × that, 0.18) while Jarvis
    # talks. Up to 0.0.35 the plugin took 0.475 for the ducking (checked in the log at the end).
    for v in (0.475, 0.1045, 0.475, 0.95):
        p.call("volume", {"v": v})
    for kind in ("dialog.listening", "dialog.thinking", "dialog.speaking_start", "dialog.speaking_end", "dialog.ended"):
        p.call("event", {"type": kind, "ts": 1, "profile": "p", "engine": "classic"})
    check(True, "dialog events accepted")

    reply, _ = p.music("next")
    check(reply["result"]["value"] is True, "next")
    status = eventually(lambda: (lambda s: s if "трек 2 из" in s else "")(status_of(p))) or status_of(p)
    print(f"     after next: {status}")
    check("трек 2 из" in status, "next moved to track 2")
    p.music("prev")
    check(eventually(lambda: "трек 1 из" in status_of(p)), "prev moved back to track 1")
    # «Алиса, дальше» while the core follows the music: the plugin moves by her log, and the core (0.10.35), reading the
    # same log, asks for the same move a moment later. One track, not two.
    p.music("state")
    p.alice(
        "[1597:1632] [2026-12-08 19:10:01.100] [sdk] [info] [alice_capability.cpp:604] onPhraseSpotted: алиса {\"version\": \"ru-RU\"}",
        "[1597:1632] [2026-12-08 19:10:01.103] [sdk] [info] [alice_state_machine.cpp:414] onAliceStateChanged: LISTENING",
        "[1597:1619] [2026-12-08 19:10:02.210] [info] [fast_command_classifier.cpp:97] Parsed frames=[personal_assistant.scenarios.player.next_track]",
        "[1597:1632] [2026-12-08 19:10:02.700] [sdk] [info] [alice_state_machine.cpp:414] onAliceStateChanged: IDLE",
    )
    time.sleep(0.8)
    reply, _ = p.music("next")
    check(reply["result"]["value"] is True, "the core's next for her «дальше» is answered")
    check(eventually(lambda: "трек 2 из" in status_of(p)), "«Алиса, дальше» moved to track 2")
    time.sleep(2)
    status = status_of(p)
    check("трек 2 из" in status, f"and the core's next for the same «дальше» did not move again: {status!r}")
    p.music("prev")
    check(eventually(lambda: "трек 1 из" in status_of(p)), "the core's prev later is a new request")

    reply, _ = p.music("repeat", on=True)
    check(reply["result"]["value"] is True and reply["result"]["state"]["repeat"] is True, "repeat on")
    p.music("repeat", on=False)
    reply, _ = p.music("seek", delta=30, abs=False)
    check(reply["result"]["value"] is True, "seek forward 30 s")

    queued = p.music("snapshot")[0]["result"]["value"]["queue"]
    reply, secs = p.music("enqueue", query="boulevard depo")
    print(f"     enqueue -> {reply.get('result', reply).get('value')} in {secs:.1f} s")
    check(reply.get("result", {}).get("value", {}).get("Title") and secs < 3, "enqueue answers while playing")
    check(eventually(lambda: p.music("snapshot")[0]["result"]["value"]["queue"] > queued), "enqueue adds the track")

    # The queue on the panel's «Плеер» (core 0.10.31): «Убрать» takes a track off by its place after the current one;
    # a tap takes it off, then asks to play it by its id. It plays now, and the queue goes on after it as it was.
    snap = p.music("snapshot")[0]["result"]["value"]
    queued, first, tapped = snap["queue"], snap["next"][0], snap["next"][1]
    reply, _ = p.music("unqueue", index=1)
    check(reply["result"]["value"] is True, "unqueue: the panel's «Убрать»")
    snap = p.music("snapshot")[0]["result"]["value"]
    check(snap["queue"] == queued - 1 and all(t["ID"] != tapped["ID"] for t in snap["next"]), "the track is off the queue")
    reply, secs = p.music("play_id", id=tapped["ID"], title=tapped["Title"], author=tapped["Author"])
    check(reply.get("result", {}).get("value", {}).get("ID") == tapped["ID"] and secs < 2,
          f"play_id of the track just taken off: no new search ({secs:.1f} s)")
    check(eventually(lambda: p.music("snapshot")[0]["result"]["value"]["track"]["ID"] == tapped["ID"]), "the tapped track plays now")
    snap = p.music("snapshot")[0]["result"]["value"]
    print(f"     after the tap: {snap['track']['Title']!r}, then {snap['next'][0]['Title']!r}")
    check(snap["next"][0]["ID"] == first["ID"], "the queue goes on after it as it was")

    reply, _ = p.music("stop")
    check(reply["result"]["value"] is True and reply["result"]["state"]["active"] is False, "stop: not active any more")
    reply, _ = p.music("state")
    check(reply["result"]["state"]["active"] is False and reply["result"]["state"]["playing"] is False, "state after stop")

    # «Подбери сам» (the core's `propose`) with no profile and nothing on: asks what, in words the core does not take
    # for an unknown operation (it would play the words as a title).
    reply, _ = p.music("propose", query="что-нибудь интересное из моих рекомендаций")
    err = reply.get("error", "")
    check("назовите жанр" in err and "неизвест" not in err, f"propose with nothing to go by asks what: {reply}")
    reply, _ = p.music("like", liked=True)
    check("неизвестная" in reply.get("error", ""), "like is unknown (no account)")

    reply, secs = p.music("play", query="skrillex")
    started(p, reply, secs, "music play «skrillex»", asked="skrillex")
    check(eventually(lambda: (p.music("state")[0]["result"]["state"]["cur"] or {}).get("Author") == "Skrillex"), "an artist's name plays the artist's account")
    # The core's «дальше» (its `related`, the model's «next»): the next track of the queue, in the words after which
    # the core ends the conversation.
    coming = p.music("snapshot")[0]["result"]["value"]["next"][0]
    reply, secs = p.music("related", expected="")
    print(f"     related -> {reply.get('result', reply).get('value')} in {secs:.1f} s")
    check(reply.get("result", {}).get("value") == f"Включил «{coming['Author']} — {coming['Title']}».", "related plays the next track and says «Включил «…».»")
    check(eventually(lambda: (p.music("state")[0]["result"]["state"]["cur"] or {}).get("ID") == coming["ID"]), "the next track plays")
    # «Подбери сам» with no profile while something plays: the tracks like it.
    reply, secs = p.music("propose", query="включи что-нибудь сам")
    started(p, reply, secs, "propose «включи что-нибудь сам» with music on")
    p.music("stop")

    # «Моё любимое»: without a profile the reason in words; with an open one (Skrillex's) its likes.
    reply, _ = p.music("play_liked", shuffle=False)
    check("не указан профиль" in reply.get("error", ""), f"no profile: the reason in words: {reply}")
    p.send({"method": "configure", "params": {"proxy": "", "originals": "да", "volume": 100, "profile": "https://soundcloud.com/skrillex/likes"}})
    p.read()
    reply, secs = p.music("play_liked", shuffle=True)
    started(p, reply, secs, "the core's play_liked (the profile's likes)", asked="ваше любимое")
    p.music("stop")
    reply, secs = p.music("propose", query="подбери сам")
    started(p, reply, secs, "propose «подбери сам» with a profile (its likes shuffled)", asked="подборку на ваш вкус")
    p.music("stop")
    reply, secs = p.music("propose", query="что-нибудь из linkin park")
    started(p, reply, secs, "propose «что-нибудь из linkin park»", asked="linkin park")
    check(eventually(lambda: "LINKIN" in (p.music("state")[0]["result"]["state"]["cur"] or {}).get("Author", "").upper()), "what is said besides the request is played")
    p.music("stop")
    answer, secs = p.say("включи моё любимое")
    print(f"     «включи моё любимое» -> {answer!r} in {secs:.1f} s")
    check(answer in ("Включаю.", "Включаю ваше любимое."), "a profile set: «включи моё любимое» without the service's name")
    check(eventually(lambda: status_of(p).startswith("Играет")), "the likes play")
    p.music("stop")

    # «Мой плейлист …»: the profile's own playlist first (Flume's open album «Palaces», said in Russian).
    p.send({"method": "configure", "params": {"proxy": "", "originals": "да", "volume": 100, "profile": "flume"}})
    p.read()
    reply, secs = p.music("play_playlist", query="паласес", shuffle=False, queue=False)
    started(p, reply, secs, "the core's play_playlist «паласес» (the profile's playlist)", asked="паласес")
    p.music("stop")
    answer, _ = p.say("саундклауд мой плейлист паласес")
    check(answer in ("Включаю.", "Ищу в SoundCloud: паласес."), f"«саундклауд мой плейлист паласес» -> {answer!r}")
    p.music("stop")

    reply, _ = p.music("play", query="zzzzqqqqxxxx9876543210notatrack")
    print(f"     nothing -> {reply}")
    if "error" in reply:
        check("ничего не нашлось" in reply["error"] and "http" not in reply["error"], "an empty search is an error in words, no address")
    else:
        check(eventually(lambda: p.music("state")[0]["result"]["state"]["active"] is False), "a slow empty search: answered at once, then the source is idle")

    # --- The plugin's own quick phrases (the core hands over the phrase, 2 s).
    answer, secs = p.say("включи на Sound Cloud Тбили")
    print(f"     voice play -> {answer!r} in {secs:.1f} s")
    check(answer == "Включаю." or (answer or "").startswith("Ищу в SoundCloud:"), "a short answer, and the conversation is closed (no passthrough)")
    check(bool(p.said_state) and p.said_state.get("active") is True, f"the answer carries the music's state for the core to follow: {p.said_state}")
    check(secs < 2, "«включи на Sound Cloud Тбили» within the 2 s of a command")
    eventually(lambda: p.music("state")[0]["result"]["state"]["playing"])
    before = p.music("state")[0]["result"]["state"]
    check(before["playing"] is True, "music started by a phrase shows in the state the core asks for")
    # The model heard the phrase too and asks the core for the same: taken over, not started again.
    reply, _ = p.music("play", query="Тбили Тёплый")
    after = reply["result"]["state"]
    print(f"     take over -> {reply['result']['value']['Title']!r}, pos {before['pos']} -> {after['pos']}")
    check(reply["result"]["value"]["ID"] == before["cur"]["ID"] and after["pos"] >= before["pos"], "the core's request takes the running session over (no restart)")
    time.sleep(1)
    reply, _ = p.music("play", query="Тбили")
    check(eventually(lambda: p.music("state")[0]["result"]["state"]["pos"] < 2.5), "a second request is a new request: it starts again")
    for phrase, expected in (("пауза", "Пауза."), ("продолжи", "Продолжаю."), ("дальше", "Следующий трек."), ("назад", "Предыдущий трек.")):
        answer, _ = p.say(phrase)
        check(answer == expected, f"{phrase!r} -> {answer!r}")
        time.sleep(1.5)
    answer, _ = p.say("включи свет")
    check(answer is None, "another phrase is still not ours while playing")

    # Queue commands by voice (0.0.21): the position, the repeat and the queue really change.
    eventually(lambda: p.music("state")[0]["result"]["state"]["playing"])
    answer, _ = p.say("перемотай на минуту вперёд")
    check((answer or "").startswith("Перематываю на 1:"), f"«перемотай на минуту вперёд» -> {answer!r}")
    check(eventually(lambda: p.music("state")[0]["result"]["state"]["pos"] >= 58), "the position jumped a minute ahead")
    answer, _ = p.say("перемотай в начало")
    check(answer == "Перематываю на 0:00.", f"«перемотай в начало» -> {answer!r}")
    check(eventually(lambda: p.music("state")[0]["result"]["state"]["pos"] < 10), "back at the start")
    answer, _ = p.say("повтори этот трек")
    check(answer == "Повторяю этот трек." and p.music("state")[0]["result"]["state"]["repeat"] is True, f"repeat on -> {answer!r}")
    answer, _ = p.say("выключи повтор")
    check(answer == "Повтор выключен." and p.music("state")[0]["result"]["state"]["repeat"] is False, f"repeat off -> {answer!r}")
    answer, _ = p.say("перемешай")
    check(answer == "Перемешал очередь.", f"«перемешай» -> {answer!r}")
    answer, secs = p.say("включи похожее")
    print(f"     «включи похожее» -> {answer!r} in {secs:.1f} s")
    check((answer or "").startswith("Включаю похожее") or (answer or "").startswith("Ищу похожее"), "«включи похожее» starts the tracks like the current one")
    check(secs < 2, "«включи похожее» within the 2 s of a command")
    answer, _ = p.say("повтори")
    check(answer is None, "«повтори» alone is not ours (the model repeats what it said)")

    # The next track is opened ahead, in the last 20 s of the current one: it starts without a pause.
    st = p.music("state")[0]["result"]["state"]
    snap = p.music("snapshot")[0]["result"]["value"]
    first_id, dur = st["cur"]["ID"], snap["dur"]
    p.music("seek", delta=max(dur - 25, 0), abs=True)
    check(eventually(lambda: p.music("state")[0]["result"]["state"]["cur"]["ID"] != first_id, secs=45), "the queue went on to the next track")
    time.sleep(2)

    answer, _ = p.say("останови музыку")
    check(answer == "Остановил.", "«останови музыку»")
    answer, _ = p.say("пауза")
    check(answer is None, "after the stop «пауза» is not ours again")

    # «Что включить?», a fragment of the name that comes first, then the title.
    answer, _ = p.say("включи саундклауд")
    check(answer == "Что включить в SoundCloud?", f"«включи саундклауд» asks what: {answer!r}")
    answer, _ = p.say("саунд")
    check(answer is None, "a fragment «саунд» of the next phrase is not a title (heard on the speaker 02.12)")
    answer, _ = p.say("тбили")
    print(f"     answer «тбили» -> {answer!r}")
    check(answer and (answer.startswith("Включаю") or answer.startswith("Ищу в SoundCloud:")), "a bare title answers «Что включить?»")
    time.sleep(3)
    answer, _ = p.say("саундклауд стоп")
    check(answer == "Остановил.", "«саундклауд стоп»")

    # --- Alice: the pause button and «Алиса, музыку останови» reach music the core does not follow.
    answer, _ = p.say("саундклауд кто там")
    check(answer == "Включаю." or (answer or "").startswith("Ищу в SoundCloud:"), "«саундклауд кто там» plays")
    time.sleep(5)  # no state polls from here on: the core does not follow this music, the button is the plugin's
    p.alice("[1597:1632] [2026-12-02 16:10:00.000] [sdk] [info] [button] Toggle play/pause")
    time.sleep(0.5)
    # Alice's player resumes her own paused track on the same press (heard on the speaker 02.12).
    p.alice_media("[1772:8788] [2026-12-02 16:21:24.388] [media] [info] [gstreamer_audio_player2.cpp:2104] [audio stream=105055028 mark=wT86Gg] Notification: Resumed")
    time.sleep(1.5)
    status = status_of(p)
    check(status.startswith("На паузе"), f"the pause button pauses the plugin's music, and hers resuming does not change it: {status!r}")
    p.alice("[1597:1632] [2026-12-02 16:10:03.000] [sdk] [info] [button] Toggle play/pause")
    time.sleep(1.5)
    check(status_of(p).startswith("Играет"), "the pause button again: it plays on")
    # «Алиса, пауза», then «Алиса, продолжи» that reached her only as Jarvis's text (heard on the speaker 02.12 16:36).
    p.alice(
        "[1597:1632] [2026-12-02 16:36:12.606] [sdk] [info] [alice_capability.cpp:604] onPhraseSpotted: алиса {\"version\": \"ru-RU\"}",
        "[1597:1632] [2026-12-02 16:36:12.609] [sdk] [info] [alice_state_machine.cpp:414] onAliceStateChanged: LISTENING",
        "[1597:1619] [2026-12-02 16:36:13.669] [info] [local_recognizer.cpp:197] LocalRecognizedPhrase: [пауза]",
        "[1597:1619] [2026-12-02 16:36:13.670] [info] [fast_command_classifier.cpp:97] Parsed frames=[personal_assistant.scenarios.player.pause]",
        "[1597:1632] [2026-12-02 16:36:14.048] [sdk] [info] [alice_state_machine.cpp:416] onRequestStateChanged: LISTENING, recognizedPhrase='Пауза'",
        "[1597:1632] [2026-12-02 16:36:14.260] [sdk] [info] [alice_state_machine.cpp:414] onAliceStateChanged: IDLE",
    )
    time.sleep(1.5)
    status = status_of(p)
    check(status.startswith("На паузе"), f"«Алиса, пауза» pauses it: {status!r}")
    p.alice(
        "[1597:1632] [2026-12-02 16:36:16.063] [sdk] [info] [alice_capability.cpp:604] onPhraseSpotted: алиса {\"version\": \"ru-RU\"}",
        "[1597:1632] [2026-12-02 16:36:16.066] [sdk] [info] [alice_state_machine.cpp:414] onAliceStateChanged: LISTENING",
        "[1597:1632] [2026-12-02 16:36:17.333] [sdk] [info] [directive_sequencer.cpp:758] routeDirective (xxd47862f7)alice_request.TEXT_INPUT via AliceCapability, vins=jarvis-1796229377317648425",
        "[1597:1615] [2026-12-02 16:36:17.341] [info] [fast_command_classifier.cpp:97] Parsed frames=[personal_assistant.scenarios.player.continue]",
        "[1597:1632] [2026-12-02 16:36:18.090] [media] [info] [media_stats.cpp:190] event=track_start, payload={\"codec\":\"AacMp4\",\"id\":\"105055028\"}",
        "[1597:1632] [2026-12-02 16:36:18.094] [sdk] [info] [alice_state_machine.cpp:414] onAliceStateChanged: IDLE",
    )
    time.sleep(1.5)
    status = status_of(p)
    check(status.startswith("Играет"), f"«Алиса, продолжи» handed to her by Jarvis resumes the plugin's music: {status!r}")
    p.alice(
        "[1597:1632] [2026-12-02 15:58:18.144] [sdk] [info] [alice_capability.cpp:604] onPhraseSpotted: алиса {\"version\": \"ru-RU\"}",
        "[1597:1632] [2026-12-02 15:58:18.147] [sdk] [info] [alice_state_machine.cpp:414] onAliceStateChanged: LISTENING",
        "[1597:1632] [2026-12-02 15:58:20.517] [sdk] [info] [alice_state_machine.cpp:416] onRequestStateChanged: LISTENING, recognizedPhrase='Музыку останови'",
        "[1597:1632] [2026-12-02 15:58:20.533] [sdk] [info] [alice_state_machine.cpp:414] onAliceStateChanged: BUSY, recognizedPhrase='Музыку останови'",
        "[1597:1632] [2026-12-02 15:58:20.982] [sdk] [info] [alice_state_machine.cpp:414] onAliceStateChanged: IDLE",
    )
    time.sleep(1.5)
    status = status_of(p)
    check(status.startswith("На паузе"), f"«Алиса, музыку останови» pauses it, as she does her own: {status!r}")

    answer, _ = p.say("саундклауд тест")
    print(f"     {answer}")
    check("Событий разговора получено 5" in answer, "the test phrase tells the state and counts the dialog events")

    # «Подробный журнал»: only then do the phrases that are not the plugin's go to the log.
    p.send({"method": "configure", "params": {"proxy": "", "originals": "да", "volume": 100, "profile": "", "verbose_log": True}})
    p.read()
    answer, _ = p.say("какая погода завтра")
    check(answer is None, "not ours with the verbose log either")

    # The queue is kept where it stopped: «продолжи» goes on from there, in this run and after a restart.
    answer, _ = p.say("саундклауд стоп")
    answer, _ = p.say("саундклауд тбили")
    check(eventually(lambda: p.music("state")[0]["result"]["state"]["playing"]), "«саундклауд тбили» plays")
    p.music("seek", delta=65, abs=True)
    check(eventually(lambda: p.music("state")[0]["result"]["state"]["pos"] >= 64), "the music is a minute into the track")
    kept_id = p.music("state")[0]["result"]["state"]["cur"]["ID"]
    answer, _ = p.say("саундклауд стоп")
    check(answer == "Остановил.", "«саундклауд стоп»")
    kept = json.loads(KEPT.read_text(encoding="utf-8")) if KEPT.exists() else {}
    print(f"     kept: track {kept.get('index', 0) + 1} of {len(kept.get('ids', []))}, {kept.get('position_ms', 0) / 1000:.0f} s, «{kept.get('name')}»")
    check(f"sc:{kept.get('ids', [0])[kept.get('index', 0)]}" == kept_id and kept.get("position_ms", 0) >= 64_000, "the stop keeps the track and its place on disk")
    answer, secs = p.say("продолжи")
    print(f"     «продолжи» after the stop -> {answer!r} in {secs:.1f} s")
    check((answer or "").startswith("Продолжаю"), "a bare «продолжи» right after the stop goes on with the kept queue")
    check(eventually(lambda: (lambda s: s["playing"] and s["cur"]["ID"] == kept_id and s["pos"] >= 60)(p.music("state")[0]["result"]["state"])),
          "the same track, from where it stopped")
    p.music("radio", on=False)
    check(RADIO_OFF.exists(), "the radio off before a restart")

    log = p.shutdown()
    check("фраза «который час»" not in log, "a phrase that is not the plugin's stays out of the log by default")
    check("фраза «какая погода завтра»" in log and "→ не моя" in log, "with «Подробный журнал» every phrase is in the log")
    check("ключ доступа готов за" in log, "the client_id is fetched at the start, before the first request")
    check("плейлист профиля «Palaces»" in log, "«паласес» is the profile's «Palaces», not «Palaces (The Remixes …)»")
    check("подобрать «подбери сам» → любимое вперемешку" in log, "«подбери сам» with a profile: its likes shuffled")
    check("подобрать «включи что-нибудь сам» → похожее" in log, "«подбери сам» with no profile: the tracks like the current one")
    check("(открыт заранее)" in log and "(заранее)" in log, "the next track was opened ahead and started from that stream")
    import re
    waits = [int(m) for m in re.findall(r"звук через (\d+) мс", log)]
    ahead_waits = [int(m) for m in re.findall(r"\(открыт заранее\)\n(?:[^\n]*\n){0,3}?player: звук через (\d+) мс", log)]
    print(f"     first sound after a track starts: {sorted(waits)[:3]}…{sorted(waits)[-3:]} ms; opened ahead: {ahead_waits} ms")
    check(ahead_waits and max(ahead_waits) < 400, "a track opened ahead sounds within 0.4 s")
    check("ядро: music play" in log, "the core's requests are in the log")
    check("Алиса: Pause → сделано" in log and "кнопка: пауза" in log, "Alice's stop (a pause) and the button are in the log")
    check("Алиса продолжила свою музыку вслед за нашей" in log, "Alice's music resumed by the button is put back on pause")
    check("Алиса: Pause → сделано" in log and "Джарвис передал Алисе: Resume → сделано" in log, "her pause and Jarvis's «продолжи» are in the log")
    check("продолжаю сохранённую очередь" in log, "the kept queue is in the log")
    check("панель: радио выключено" in log and "панель: радио включено" in log, "the panel's «Радио» is in the log")
    check("ядро: включить «кино»" in log and "«кино» уже играет" not in log, "the radio-off request started a new queue")

    # --- A new run of the plugin (an update, a restart of the core): the queue kept by the last one goes on.
    p = Plugin("protocol-test-2.log")
    p.init()
    check(radio_shown(p) is False, "after a restart the radio stays off")
    answer, secs = p.say("продолжи")
    print(f"     «продолжи» after a restart -> {answer!r} in {secs:.1f} s")
    check((answer or "").startswith("Продолжаю"), "after a restart a bare «продолжи» goes on with the kept queue")
    check(eventually(lambda: (lambda s: s["playing"] and s["cur"]["ID"] == kept_id and s["pos"] >= 60)(p.music("state")[0]["result"]["state"])),
          "after a restart: the same track, from where it was")
    check(radio_shown(p) is False, "the kept queue goes on without the radio")
    reply, _ = p.music("radio", on=True)
    check(radio_shown(p) is True and not RADIO_OFF.exists(), "the radio on again after the restart")
    p.music("stop")

    # «Новинки»: the newest tracks of the accounts an open profile follows (Skrillex follows about a hundred).
    p.send({"method": "configure", "params": {"proxy": "", "originals": "да", "volume": 100, "profile": "skrillex"}})
    p.read()
    answer, secs = p.say("включи новинки моих подписок")
    print(f"     «включи новинки моих подписок» -> {answer!r} in {secs:.1f} s")
    check(answer in ("Включаю.", "Собираю новинки ваших подписок."), "a profile set: «включи новинки моих подписок» without the service's name")
    check(eventually(lambda: p.music("state")[0]["result"]["state"]["playing"], secs=40), "the newest tracks of the subscriptions play")
    p.music("stop")
    reply, secs = p.music("play", query="новинки подписок")
    started(p, reply, secs, "the core's play «новинки подписок»", asked="новинки подписок")
    p.music("stop")

    # A genre or a mood: SoundCloud's tag, not the words in titles.
    answer, _ = p.say("саундклауд включи что-нибудь спокойное")
    check(answer in ("Включаю.", "Ищу в SoundCloud: спокойное."), f"«саундклауд включи что-нибудь спокойное» -> {answer!r}")
    check(eventually(lambda: p.music("state")[0]["result"]["state"]["playing"]), "a mood plays")
    reply, secs = p.music("play", query="техно")
    started(p, reply, secs, "the core's play «техно» (the genre)", asked="техно")
    p.music("stop")
    log2 = p.shutdown()
    check("сохранённая очередь:" in log2 and "продолжаю сохранённую очередь" in log2, "the new run read the kept queue and went on with it")
    check("радио выключено в «Плеере» панели" in log2, "the new run read the radio turned off")
    check("новинки подписок Skrillex: подписок" in log2, "«новинки» read the accounts the profile follows")
    check("жанр или настроение «chill»" in log2 and "жанр или настроение «techno»" in log2, "«спокойное» and «техно» are played by their tags")
    check("тег «chill»: из " in log2, "the tracks of «chill» that do not fit the mood are left out")
    # The install counter runs only in the speaker's plugin folder: never from a test on the PC.
    check("громкость музыки от ядра: 50%" in log and "громкость музыки от ядра: 100%" in log, "the core's 0.475 is the level of the music (50 %), not the ducking")
    check("плагин уже выполнил по её журналу" in log, "the core's next for Alice's «дальше» was left undone")
    check("счётчик установок" not in log + log2 and not (ROOT / "dist" / "counter.json").exists(), "the install counter does not run on the PC")
    print(f"\n{'ALL OK' if not check.failed else str(check.failed) + ' FAILED'}; the plugin's logs: protocol-test.log, protocol-test-2.log")
    sys.exit(1 if check.failed else 0)


main()
