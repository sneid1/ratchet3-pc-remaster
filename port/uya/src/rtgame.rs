//! The game thread of `uya play`, on the port's own runtime (PLAN item 0; the only one since 0.6): the game's code as `port/uyatr`
//! translated it (`translated/uya`, never committed), on `uyart`'s machine, with no rac-rs crate between. Each field it reads the
//! input, runs the field (`Machine::field`), and sends the renderer a `Frame`: the field's GS jobs as the DMA kicks handed them over,
//! with each VIF1 chain's blocks, and the EE RAM they were built from. The game's sound calls go to the port's sound engine
//! (`snd::Engine`, `SndModule`), which the live audio (`audio.rs`) pulls after each field.

use super::{Event, Frame, Msg, FIELD, LEVEL_AUTOSAVE, LEVEL_SAVING, MC_CONTINUE, MC_CONTINUE_YES, MC_CREATE, MC_CREATE_YES, MC_HIDDEN, MC_MESSAGE, RAM, SAVE_CARD};
use crate::input::Input;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use winit::event_loop::EventLoopProxy;

fn rd32(ram: &[u8], a: u32) -> u32 {
    u32::from_le_bytes(ram[a as usize..a as usize + 4].try_into().expect("4 bytes"))
}

/// The sound module's two servers (0x123456, 0x123457) on the runtime: each call goes to the port's sound engine, which the
/// live audio's mixer also pulls (`Audio::engine`). With it, every level's globals: `respawn_music`.
struct SndModule(Arc<Mutex<crate::snd::Engine>>, Vec<uyafmt::levelcode::LevelGlobals>);

/// The runtime's EE memory and disc as the sound engine reaches them.
struct SndHost<'a> {
    host: &'a mut dyn uyart::iop::SoundHost,
    /// The disc reads of the call made before the engine's lock was taken (`snd::rpc::prefetch`).
    ahead: crate::snd::rpc::Prefetch,
}

impl crate::snd::rpc::Host for SndHost<'_> {
    fn read_ee(&mut self, addr: u32, len: usize) -> Result<Vec<u8>, String> {
        self.host.read_ee(addr, len)
    }
    fn write_ee(&mut self, addr: u32, bytes: &[u8]) -> Result<(), String> {
        self.host.write_ee(addr, bytes)
    }
    fn read_disc(&mut self, lba: u32, sectors: u32) -> Result<Vec<u8>, String> {
        if let Some(bytes) = self.ahead.take(lba, sectors) {
            return Ok(bytes);
        }
        self.host.read_disc(lba, sectors)
    }
    fn disc_sectors(&mut self) -> u64 {
        self.host.disc_sectors()
    }
    fn read_iop(&mut self, addr: u32, len: usize) -> Result<Vec<u8>, String> {
        self.host.read_iop(addr, len)
    }
}

/// The game's sound calls since the last 300-field line, the nanoseconds they waited for the engine's lock (the mixer thread
/// holds it while it makes the frames: `audio::mix`), and the longest wait.
static SND_WAITS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

impl uyart::iop::Sound for SndModule {
    fn call(&mut self, host: &mut dyn uyart::iop::SoundHost, sid: u32, fno: u32, send: &[u8]) -> Result<Vec<u8>, String> {
        // The call's disc reads are made before the engine's lock is taken: the mixer thread makes the device's frames through it.
        let ahead = crate::snd::rpc::prefetch(&mut SndHost { host: &mut *host, ahead: Default::default() }, &self.0, sid, fno, send)?;
        let t = Instant::now();
        let mut e = crate::audio::call_lock(&self.0)?;
        let waited = t.elapsed().as_nanos() as u64;
        SND_WAITS[0].fetch_add(1, Ordering::Relaxed);
        SND_WAITS[1].fetch_add(waited, Ordering::Relaxed);
        SND_WAITS[2].fetch_max(waited, Ordering::Relaxed);
        let stops = e.stops();
        let r = e.call(&mut SndHost { host, ahead }, sid, fno, send)?;
        if e.stops() != stops {
            respawn_music(host, &self.1)?;
        }
        Ok(r)
    }
}

/// The music a respawn starts, looked at as the game stops everything (command 0x18: the respawn, func_L01_003EF740, stops
/// every sound at +0x28 (func_003A0010), and reads the track it will start only after, at +0x38 to +0x50). With a continue point taken, the
/// respawn starts the track the snapshot was taken with (`levelcode::CONTINUE_TRACK`), never the one playing; a snapshot taken
/// with no track (-1) starts nothing, and nothing starts music again until a continue point is taken with music playing:
/// func_0039C8A8 takes no negative track, and the music's own restart (func_0039CEA8) wants the flag that only a start sets.
/// The music record's track is -1 whenever no stream plays (func_0039CC98's last lines), so a continue point taken before
/// the level's music starts is such a one: the player's save on level 9 loads with it (28 November 2026: "I loaded in, died
/// about a minute in, the music was gone"; the play.log of that death: track 8 playing, the snapshot's track -1).
///
/// Such a snapshot is given the track playing as everything stops, so the respawn starts that one; a snapshot with a track is
/// the game's, and stays. The write is made at once (`SoundHost::poke_ee`): through `write_ee` it landed at the next vertical
/// blank, after the respawn had read the snapshot, and the music stayed off (the same day: "Its not fixed btw"). What the stop
/// found is said in the play log.
fn respawn_music(host: &mut dyn uyart::iop::SoundHost, levels: &[uyafmt::levelcode::LevelGlobals]) -> Result<(), String> {
    use uyafmt::levelcode::{CONTINUE_TRACK, MUSIC_TRACK};
    let word = |host: &mut dyn uyart::iop::SoundHost, a: u32| -> Result<u32, String> { Ok(u32::from_le_bytes(host.read_ee(a, 4)?.try_into().expect("4 bytes"))) };
    let level = word(host, crate::LEVEL_CURRENT)?;
    // A level whose code is in RAM (not the front end, nor a level still loading over the last one's).
    let Some(g) = levels.iter().find(|g| g.level as u32 == level) else { return Ok(()) };
    if [word(host, g.anchor)?, word(host, g.anchor + 4)?] != g.anchor_words {
        return Ok(());
    }
    let (track, flags_state, handle) = (word(host, MUSIC_TRACK)? as u16 as i16, word(host, MUSIC_TRACK + 4)?, word(host, MUSIC_TRACK - 4)?);
    let (taken, kept) = (word(host, g.continue_point)?, word(host, g.continue_point + CONTINUE_TRACK)? as i32);
    let given = taken == 1 && kept == -1 && (0..256).contains(&track);
    if given {
        host.poke_ee(g.continue_point + CONTINUE_TRACK, &(track as i32).to_le_bytes());
    }
    println!(
        "sound: level {level}: everything stops with music track {track} (state {}, flags {:#x}, handle {handle:#x}); continue point taken {taken}, its track {kept}{}",
        (flags_state >> 16) as u16 as i16,
        flags_state as u16,
        if given { format!(": none, so it has track {track} now, for the respawn to start") } else { String::new() }
    );
    Ok(())
}

/// The game's movie player (`uyart::machine::movie_player`: a0 the PSS's sector, a1 its bytes, a3 the language) to the port's
/// movie decoder; true when the movie was skipped.
fn movie(_c: &mut uyart::Cpu, a: [u32; 4]) -> bool {
    crate::cinema::play_movie(a[0], a[1], a[2])
}

/// The front end's own `request_level_change` (rac3-decomp func_0038E5B8; in this disc's main program at 0x393110), the copy the
/// front end's NEW GAME uses.
const FRONT_REQUEST: u32 = 0x39_3110;
/// Its first four code words, the same in every copy (the front end's and each level program's).
const REQUEST_SIG: [u32; 4] = [0x27bd_ffe0, 0xffb0_0010, 0xafa4_0000, 0x00a0_802d];
/// The game's own 16:9 option (option_widescreen, a byte of the options at 0x143950 + 0xAD): held at 0 (`game`).
const WIDESCREEN_BYTE: usize = 0x14_39FD;
/// The game's options (0x143950, which a save keeps; `WIDESCREEN_BYTE` is one of them) hold the camera options of each camera
/// setting, a row 0x10 apart (third person, lock-strafe, first person): the vertical invert (its Options' UP/DOWN MOVEMENT) at
/// +0x14, the horizontal (LEFT/RIGHT MOVEMENT) at +0x44 and the speed at +0x74, 1 INVERTED and 0 NORMAL as the Options show
/// them. A level's start copies them into the camera's own rows, player 0's (hero_level_start, Veldin 0x4DBB60:
/// camera_invert_v_options 0x143A10, camera_invert_h_options 0x143A70, camera_speed_options 0x143AD0). The main program's own
/// data, which a new game keeps, has every vertical INVERTED and the third person's horizontal INVERTED (the other two NORMAL):
/// the stick turns the camera the other way from a PC game's. The player (16 November 2026): "the default should be not
/// inverted". They are set NORMAL once, at the first field the main program's own options are in RAM (`new_game_camera`), before
/// a save can be loaded; a loaded save brings its own.
const CAMERA_INVERT_V: usize = 0x14_3964;
const CAMERA_INVERT_H: usize = 0x14_3994;
/// The step from one camera setting's row of the options to the next.
const CAMERA_ROW: usize = 0x10;

/// Whether RAM holds the main program's own camera invert options (`CAMERA_INVERT_V`): every vertical 1, the horizontal 1 in
/// the third person row and 0 in the other two.
fn new_game_camera(ram: &[u8]) -> bool {
    let w = |a: usize| u32::from_le_bytes(ram[a..a + 4].try_into().expect("4 bytes"));
    (0..3).all(|k| w(CAMERA_INVERT_V + CAMERA_ROW * k) == 1 && w(CAMERA_INVERT_H + CAMERA_ROW * k) == u32::from(k == 0))
}
/// The game's current mode while the quick-select ring is held open in play (`menus::Menus::game_mode`).
const QUICK_RING: u32 = 4;

/// The port's runtime as the control channel drives it (`control::Game`): EE RAM, and the game's own level request; the warps
/// waiting for the game to ask for levels (`--warp`'s queue), the menus that say when it does, and the field about to run.
struct RtGame<'a>(&'a mut uyart::Machine, &'a mut Warps, &'a mut crate::menus::Menus, u64);

/// The warps not yet asked for: the level and the field after which it is.
type Warps = std::collections::VecDeque<(u32, u64)>;

impl crate::control::Game for RtGame<'_> {
    fn rd8(&mut self, a: u32) -> u8 {
        self.0.ram[a as usize & (RAM - 1)]
    }
    fn wr8(&mut self, a: u32, v: u8) {
        self.0.ram[a as usize & (RAM - 1)] = v;
    }
    fn rd32(&mut self, a: u32) -> u32 {
        rd32(&self.0.ram, a)
    }
    /// Now when the game itself asks for levels in the state it is in (`Menus::asks_levels`), else queued as a `--warp` of this
    /// field, asked for at the first field it does.
    fn request_level(&mut self, level: u32) -> Result<String, String> {
        if self.2.asks_levels(&self.0.ram[..RAM]) {
            return request_level(self.0, level);
        }
        self.1.push_back((level, self.3 - 1));
        Ok(format!("warp to {level} when the game asks for levels (its mode is {:?}: not in play)", self.2.game_mode(&self.0.ram[..RAM])))
    }
    fn request_scene(&mut self, record: u32) -> Result<String, String> {
        request_scene(self.0, record)
    }
    fn request_mode(&mut self, mode: u32, arg: u32) -> Result<String, String> {
        let f = level_function(self.0, "game_mode_request", |m, a| (0..3).all(|k| rd32(&m.ram, a + 4 * k) == MODE_REQUEST_SIG[k as usize]))?;
        match self.0.call_between(f, &[mode, 1, arg, 0, 0])? as i32 {
            0 => Ok(format!("level {}'s mode {mode} with {arg} asked for", rd32(&self.0.ram, crate::LEVEL_CURRENT))),
            r => Err(format!("ask {mode} {arg}: game_mode_request at {f:#x} returned {r}")),
        }
    }
    fn request_chunk(&mut self, loader: u32, chunk: u32) -> Result<(), String> {
        if self.game_mode() != Some(0) { return Err("chunk: the level must be in play".into()); }
        // The LEVEL header in the game's table of contents. Blocks 4..6 hold the three chunks.
        let header = 0x16_0c40 + 0x79a0;
        if chunk > 2 || rd32(&self.0.ram, header + 0x34 + chunk * 8) == 0 {
            return Err(format!("level {} has no chunk {chunk}", rd32(&self.0.ram, crate::LEVEL_CURRENT)));
        }
        self.0.queue_chunk(loader, chunk)
    }
    fn loading_chunk(&self) -> bool { self.0.loading_chunk() }
    fn game_mode(&mut self) -> Option<u32> {
        self.2.game_mode(&self.0.ram[..RAM])
    }
    fn set(&mut self, pairs: &str) -> Result<(), String> {
        self.2.settings.set_pairs(pairs)
    }
}

/// The first words of the level program's game_mode_request (Veldin's func_L01_00457288, level 9's 0x470CF8: `beqz $t0`,
/// `daddu $t3, $a0, $zero`, `sb $zero, 0($t0)`). It stores the cutscene it asks for with `sw $a2, imm($gp)` in its first 40 words, at
/// the level's own small data (Veldin gp - 0x4AF0, level 9 gp - 0x4B30); the mode switch passes it to the cutscene's start
/// (func_L01_004B5C78).
const MODE_REQUEST_SIG: [u32; 3] = [0x1100_0002, 0x0080_582d, 0xa100_0000];

/// Plays the level's in-engine cutscene `record` as the game asks for one: its own game_mode_request(2, 1, record, 0, 0), called
/// between fields (mode 2, the cutscene; 1, the mode in play kept to come back to; an id below 100 is the level's own SCENE record,
/// func_L01_004AD7B0). The game's mode switch fades out and starts it over the next fields.
fn request_scene(m: &mut uyart::Machine, record: u32) -> Result<String, String> {
    let gp = m.main_gp()?;
    let f = level_function(m, "game_mode_request", |m, a| (0..3).all(|k| rd32(&m.ram, a + 4 * k) == MODE_REQUEST_SIG[k as usize])).map_err(|e| format!("scene: {e}"))?;
    let asked_at = (0..40).map(|k| rd32(&m.ram, f + 4 * k)).find(|w| w >> 16 == 0xaf86).map(|w| gp.wrapping_add(w as u16 as i16 as i32 as u32)).ok_or_else(|| format!("scene: game_mode_request at {f:#x} stores no $a2 at $gp"))?;
    if record >= 100 {
        return Err(format!("scene {record}: a level's own records are below 100"));
    }
    let result = m.call_between(f, &[CUTSCENE_MODE, 1, record, 0, 0])? as i32;
    if result != 0 {
        return Err(format!("scene {record}: game_mode_request at {f:#x} returned {result}"));
    }
    let asked = rd32(&m.ram, asked_at);
    if asked != record {
        return Err(format!("scene {record}: game_mode_request at {f:#x} did not take it (the cutscene asked for is {asked})"));
    }
    Ok(format!("level {}'s scene {record} asked for", rd32(&m.ram, crate::LEVEL_CURRENT)))
}

/// The game's current mode while a cutscene plays (`menus::Menus::game_mode`), its in-engine cutscenes' SCENE records.
const CUTSCENE_MODE: u32 = 2;

/// The mouse aim (PLAN 10; always on with the keyboard and mouse, the player, 15 November 2026: "Aiming fixes shouldnt be
/// optional"). The game has a lock-strafe camera of its own (its Options' CAMERA, camera_setting 0x1439F4: 0 third person, 1
/// lock-strafe, 2 first person): the hero's free-look camera (fps_cam, 0x1A6120) turned by the right stick, the hero facing
/// where it looks, his guns bent towards the point its ray hits (aim_bend_to_point, Veldin 0x4C7010; fps_aim_pos 0x1A6230).
/// While the keyboard and mouse are the device in use and a level runs (not a menu: the options there are the player's own),
/// the hero's code reads the option as lock-strafe (`uyart::set_aim`, uyatr's `CAMERA_SETTING`), unless the player's option is
/// first person, which is the free-look camera too (hero_camera_mode 2, with the same buttons: hero_pad_button_for and
/// pad_button_for remap for every option but 0); while that camera is the hero's (hero_camera_mode 1 or 2) the mouse turns it
/// itself: its look moved by the mouse before the field (`fps_turn`: its yaw and pitch while the hero stands upright, its look
/// direction while he is tilted, as underwater), the right stick at rest (`Input::direct`), so the turn is the mouse's own,
/// without the stick's ramp. A pad plays with the player's own option, as the game does. When the device changes in play the
/// hero's camera is set up for the other (`hero_mode`, hero_camera_set, as the game's options and quick select do). Where the
/// game's follow camera runs instead (hero_camera_mode 0) the mouse turns that by angle too (`follow_turn`); in the hovership
/// it turns the ship and tilts its aim, and the chase camera follows, as the right stick does (`hovership_turn`); manning a
/// plasma turret it turns and tilts the turret, its camera with it (`turret_turn`); in the car, where the right stick does
/// nothing, it does nothing.
///
/// The crosshair (the player, 16 November 2026: "set up the full correct crosshair per gun and view mode") is each gun's own:
/// its update draws it (crosshair_colour, Veldin 0x4C7588, then reticle_marker_add 0x3F4D78) by its own test, so each gun shows
/// it in the view modes the game does: the Shock Blaster and its Shock Cannon and the Plasma Storm while the hero's camera is the
/// free-look one (hero_camera_mode not 0) or the hero aims (hero_state 0x1A71A4 is 29); the Plasma Coil and the Disc Blade only
/// with the free-look camera; the N60 and its N90, the Suck Cannon, the Rift Inducer and the Annihilator by tests of their own,
/// whatever the camera. With the view mode the player's (a pad's option; the mouse's lock-strafe or first person), the game's
/// own code does the rest.
const HERO_CAMERA_MODE: u32 = 0x1A_6290;
/// Player 0's camera option (camera_setting), as `uycpu::CAMERA_SETTING`.
const CAMERA_SETTING: u32 = 0x14_39F4;
/// fps_cam's yaw and pitch (radians; the pitch positive looking down).
const FPS_YAW: u32 = 0x1A_6160;
const FPS_PITCH: u32 = 0x1A_6180;
/// fps_cam's target tracking gains, yaw then pitch (+0x74, +0x78: 0.666 and 0.85, set when the camera starts). fps_cam_update's
/// strafe tracking (Veldin 0x411110-0x4112C4, every story level's copy alike) turns the camera after a target the hero moves
/// across, by the movement across the view over the target's distance times the target's weight times these, up to 0.026
/// radians a field: the pull a mouse turn away from a target fights. LOCK-ON CAMERA PULL writes them each field in a level as
/// the game's own times its factor (`Settings::lock_pull`); the game sets them only as its camera starts (a value written in
/// Veldin stayed 300 fields), so a value that is not the one written last is the game's own, taken again.
const FPS_TRACK: u32 = 0x1A_6194;
/// The turn per mouse count at the mouse's camera speed 100 (radians: 0.11 degrees; 800 counts an inch turn 92 degrees).
const MOUSE_RAD: f64 = 0.002;
/// fps_cam's two forms (fps_cam_update, Veldin 0x410B08, every story level's copy alike). Its flags (+0xE0, a halfword): bit 1
/// (2) set while the hero stands upright (0x50EE90 calls 0x410AA0, which sets it, while the hero's up row is within 0.26 degrees
/// of vertical, and 0x410A90, which clears it, while he is tilted: swimming underwater he pitches as he dives and rises). Set,
/// the yaw and pitch are the camera's state. Clear, with its frame pointer (+0xE8: the hero's frame 0x1A6060, rows forward,
/// right and up, the up GameCamera's, set by hero_level_start) not 0, the state is the look direction in the world (+0xF0): each
/// update takes the yaw and pitch from it again in that frame (through the frame's inverse at +0xEC) before the stick turns
/// them, and writes it back from them, so a yaw or pitch written before the field is lost there.
const FPS_FLAGS: u32 = 0x1A_6200;
const FPS_UPRIGHT: u16 = 2;
const FPS_FRAME: u32 = 0x1A_6208;
const FPS_LOOK: u32 = 0x1A_6210;
/// fps_cam's pitch limits, which its update holds the pitch within: +0xB4 the most it looks down (hero_camera_set), +0xB8 the
/// most it looks up, negative (0x50EE90).
const FPS_PITCH_DOWN: u32 = 0x1A_61D4;
const FPS_PITCH_UP: u32 = 0x1A_61D8;
/// The hovership (moby class 0x107E, the ship the hero flies on Tyhrranosis Ranger Missions, level 29; its update, controls and
/// chase camera are the same functions on levels 18, 20, 26 and 29: on 29 its update 0x34EF28, its controls 0x34CCC8 and
/// 0x34D6A0, camera type 0x1D's 0x3F82E8 and 0x3F8980). The hero boards it from its state 3: hero_state (0x1A71A4) becomes 0x31,
/// the hero's vehicle (hero +0x19E0, 0x1A65C0) the ship, and the ship's state (moby +0x95) 4, then 5 while he flies it, in which
/// its controls read the pad. The right stick's vertical turns its aim (its variables, moby +0x68, +0x350: radians, positive the
/// nose and the chase camera down; the stick adds 0.012 a frame at full push, which the game then holds within 7 to 35 degrees,
/// or -25 to 30 where the ship's +0x3BC is set). The stick's horizontal turns the ship: 0.0024 rad a frame at full push (right
/// negative, the game's LEFT/RIGHT MOVEMENT option applied) added to its turn rate (+0x2A8, which falls to 0.9 of itself each
/// frame), by which the ship turns its heading each frame: where +0x3BC is clear its heading frame (+0x2D0 forward, +0x2E0 the
/// side, +0x2F0 up, the ground's up under it; the moby's rows are copied from it), where it is set its yaw (moby +0xF8). It also
/// leans the flaps and shifts the chase camera's look point up to 1.4 units aside while held (0x34D6A0, 0x3F8980). Free-look is
/// not allowed in state 0x31 (0x50FF18), so hero_camera_mode is 0, and the camera is type 0x1D's, not the follow camera.
///
/// The car (moby classes 0x1A17, on Tyhrranosis, Aridia, level 20 and Tyhrranosis Ranger Missions, and 0x107C on level 24,
/// whose code is the same: boarded by 0x3C9218, Tyhrranosis 0x3C91D8 sets hero_state 0x31, the hero's vehicle and camera type
/// 0x1D) reads no right stick: its controls read the left stick's horizontal (0x1A6E40) and the buttons, and camera type 0x1D
/// follows it by its speed alone. So the mouse has nothing to turn there, as a pad's right stick has not.
///
/// The plasma turret (moby class 0x1AD5, 6869: Marcadia's battle missions, level 4, Turret Command among them, and Kerwan Ranger
/// Missions, level 26; its update is the same code on both, 0x3CF6C8 on 4, 0x3BCDB8 on 26). The hero mans it by stepping onto
/// it: hero_state 0x31, the hero's vehicle the turret, the turret's state (moby +0x20, moby_set_state) 2 while he mans it, in which
/// its update reads the pad. The two sticks' horizontals added (held within -1 to 1) push its yaw rate (its variables +0xC0;
/// right negative), the verticals its pitch rate (+0xC4; up positive with UP/DOWN MOVEMENT NORMAL, the current camera setting's
/// option applied, and in first person its LEFT/RIGHT MOVEMENT to the horizontal); each frame the rates are added to its yaw
/// (moby +0xF8) and its pitch (+0xA0: radians, positive the barrel up, held within 30 degrees either way), then fall off. Its
/// barrel and its camera are placed from that yaw and pitch, so the mouse turns them by angle there, the sticks at rest
/// (`turret_turn`). The turrets exist only for their missions: a level without one running deletes them (moby_delete, Marcadia
/// 0x445660: state -3).
const HERO_STATE: u32 = 0x1A_71A4;
const HERO_PILOTS: u32 = 0x31;
const HERO_VEHICLE: u32 = 0x1A_65C0;
const MOBY_CLASS: u32 = 0xAA;
const MOBY_STATE: u32 = 0x95;
const MOBY_VARS: u32 = 0x68;
const MOBY_YAW: u32 = 0xF8;
const HOVERSHIP: u16 = 0x107E;
const HOVERSHIP_FLOWN: u8 = 5;
const HOVERSHIP_AIM: u32 = 0x350;
const HOVERSHIP_FLAT: u32 = 0x3BC;
const HOVERSHIP_FORWARD: u32 = 0x2D0;
const HOVERSHIP_SIDE: u32 = 0x2E0;
const HOVERSHIP_UP: u32 = 0x2F0;
const TURRET: u16 = 0x1AD5;
const TURRET_STATE: u32 = 0x20;
const TURRET_MANNED: u8 = 2;
const TURRET_PITCH: u32 = 0xA0;
/// hero_camera_set(mode), every story level's own copy (Veldin 0x510530), by its first words.
const HERO_CAMERA_SET_SIG: [u32; 8] = [0x27bd_ffe0, 0xffb1_0008, 0xffb0_0000, 0x0080_882d, 0x1620_0023, 0xffbf_0010, 0x3c02_001a, 0x2403_0001];

/// The follow camera (hero_camera_mode 0: swimming, a ledge, a vehicle) is turned by the mouse the same way, by angle, by moving
/// its own state: the arm from the look point to the camera (`FOLLOW_ARM`, follow block +0x180; camera_manual_input, Veldin
/// 0x3E7668, rotates it by the right stick's turn each frame about the camera's up axis, and its tilt about the horizontal one).
/// Where it lives comes from the level's own code, as every level's globals do: GameCamera (`LevelGlobals::camera`, found by
/// `uyafmt::levelcode`) holds the current camera mode's object at +0x50 (camera_select, Veldin 0x3F1BE0, writes it through
/// camera_switch), whose +0x8C is the mode (0 the follow camera) and +0x70 the follow block; GameCamera +0x80 is the up axis
/// camera_manual_input turns the arm about (its table at +0x60, the same +0x60 in every level's copy). No right stick is pushed
/// and no virtual stick (+0x1FC) is set: the arm itself moves, and the game's own springs (camera_place) follow it.
const GAME_CAMERA_OBJECT: u32 = 0x50;
const GAME_CAMERA_UP: u32 = 0x80;
const CAMERA_OBJECT_MODE: u32 = 0x8C;
const CAMERA_OBJECT_FOLLOW: u32 = 0x70;
const FOLLOW_ARM: u32 = 0x180;
const FOLLOW_ARM_REACHED: u32 = 0x190;
const FOLLOW_CAMERA: u32 = 0x00;
const FOLLOW_CAMERA_LAST: u32 = 0x230;
const FOLLOW_LOOK: u32 = 0xB0;
/// How far the mouse tilts the follow camera's arm up or down (radians): the right stick's own limit, 40 degrees
/// (camera_manual_input's 0x3F32B8C2).
const FOLLOW_TILT: f64 = 0.698_131_7;

/// The follow block of the level's follow camera while it is the camera in use (GameCamera's current mode object is mode 0), or
/// None while another camera is (a fixed one, a cutscene's, the look or lock-strafe cameras) or none yet.
fn follow_block(ram: &[u8], gc: u32) -> Result<Option<u32>, String> {
    let inside = |a: u32| (0x10_0000..RAM as u32 - 0x400).contains(&a);
    let obj = rd32(ram, gc + GAME_CAMERA_OBJECT);
    // Until the level's camera manager has run its first frame no mode is current.
    if obj == 0 {
        return Ok(None);
    }
    if !inside(obj) {
        return Err(format!("the mouse turns the follow camera: GameCamera {gc:#x} holds no camera object ({obj:#x})"));
    }
    if u16::from_le_bytes([ram[(obj + CAMERA_OBJECT_MODE) as usize], ram[(obj + CAMERA_OBJECT_MODE) as usize + 1]]) != 0 {
        return Ok(None);
    }
    let block = rd32(ram, obj + CAMERA_OBJECT_FOLLOW);
    if !inside(block) {
        return Err(format!("the mouse turns the follow camera: the follow camera's object {obj:#x} holds no block ({block:#x})"));
    }
    Ok(Some(block))
}

/// Turns the follow camera about its look point by the mouse's motion `look` (counts at the mouse's speed, inversion applied: x
/// right, y down): right turns the view right about the camera's up axis; down tilts it down, the camera rising, within
/// `FOLLOW_TILT`. The camera's whole orbit moves together: the arm (+0x180), the arm the springs have reached (+0x190), the
/// camera (+0x00) and last frame's (+0x230), each about the look point (+0xB0): camera_arm_drag (Veldin 0x3E7A70) draws the arm
/// back 85% a frame towards the camera's last position, so an arm turned alone is undone by the next frame.
fn follow_turn(ram: &mut [u8], gc: u32, block: u32, look: (f64, f64)) {
    let v3 = |ram: &[u8], a: u32| [0, 4, 8].map(|k| f32::from_bits(rd32(ram, a + k)) as f64);
    let dot = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let cross = |a: [f64; 3], b: [f64; 3]| [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]];
    // v turned by `angle` about the unit axis `k` (Rodrigues).
    let turn = |v: [f64; 3], k: [f64; 3], angle: f64| {
        let (s, c) = angle.sin_cos();
        let (x, d) = (cross(k, v), dot(k, v));
        [0, 1, 2].map(|i| v[i] * c + x[i] * s + k[i] * d * (1.0 - c))
    };
    let unit = |a: [f64; 3]| a.map(|x| x / dot(a, a).sqrt());
    let (arm, up, centre) = (v3(ram, block + FOLLOW_ARM), unit(v3(ram, gc + GAME_CAMERA_UP)), v3(ram, block + FOLLOW_LOOK));
    // The yaw about the up axis: a positive angle turns the view left (counter-clockwise seen from above), so the mouse turns by
    // minus its motion.
    let yaw = -look.0 * MOUSE_RAD;
    let turned = turn(arm, up, yaw);
    // The tilt: the arm's elevation above the plane normal to the up axis, raised about the horizontal axis (flat x up).
    let elevation = (dot(turned, up) / dot(turned, turned).sqrt()).asin();
    let tilt = (elevation + look.1 * MOUSE_RAD).clamp(-FOLLOW_TILT, FOLLOW_TILT) - elevation;
    let flat = [0, 1, 2].map(|i| turned[i] - up[i] * dot(turned, up));
    let axis = unit(cross(flat, up));
    let moved = |v: [f64; 3]| turn(turn(v, up, yaw), axis, tilt);
    let write = |ram: &mut [u8], a: u32, v: [f64; 3]| {
        for (i, x) in v.iter().enumerate() {
            let at = a as usize + 4 * i;
            ram[at..at + 4].copy_from_slice(&(*x as f32).to_le_bytes());
        }
    };
    for a in [FOLLOW_ARM, FOLLOW_ARM_REACHED] {
        let v = v3(ram, block + a);
        write(ram, block + a, moved(v));
    }
    for a in [FOLLOW_CAMERA, FOLLOW_CAMERA_LAST] {
        let p = v3(ram, block + a);
        let r = moved([0, 1, 2].map(|i| p[i] - centre[i]));
        write(ram, block + a, [0, 1, 2].map(|i| centre[i] + r[i]));
    }
}

/// Turns the hero's free-look camera by the mouse's motion `look` (counts at the mouse's speed, inversion applied: x right, y
/// down): right turns the view right, down tilts it down. Upright (`FPS_FLAGS`) its yaw and pitch move, and the game's own turn
/// keeps the pitch within its limits. Tilted the look direction (`FPS_LOOK`) turns instead, about the frame's up axis, its tilt
/// held within the camera's pitch limits (`FPS_PITCH_DOWN`, `FPS_PITCH_UP`), so that the yaw and pitch the update takes from it
/// are the ones the mouse turned to.
fn fps_turn(ram: &mut [u8], look: (f64, f64)) -> Result<(), String> {
    let upright = u16::from_le_bytes([ram[FPS_FLAGS as usize], ram[FPS_FLAGS as usize + 1]]) & FPS_UPRIGHT != 0;
    let frame = rd32(ram, FPS_FRAME);
    if upright || frame == 0 {
        wrf(ram, FPS_YAW, wrap(rdf(ram, FPS_YAW) + mouse_yaw(look)));
        wrf(ram, FPS_PITCH, rdf(ram, FPS_PITCH) + look.1 * MOUSE_RAD);
        return Ok(());
    }
    if !(0x10_0000..RAM as u32 - 0x30).contains(&frame) {
        return Err(format!("the mouse turns the free-look camera: its frame is at {frame:#x}"));
    }
    let (up, at) = (unit(v3(ram, frame + 0x20)), unit(v3(ram, FPS_LOOK)));
    // The look's pitch (positive down) and its heading on the plane normal to the up axis; the limits keep it off the pole.
    let rise = dot(at, up).clamp(-1.0, 1.0);
    let heading = about(unit([0, 1, 2].map(|i| at[i] - up[i] * rise)), up, mouse_yaw(look));
    let (most_up, most_down) = (rdf(ram, FPS_PITCH_UP), rdf(ram, FPS_PITCH_DOWN));
    if !(most_up <= most_down) {
        return Err(format!("the mouse turns the free-look camera: its pitch limits are {most_up} up and {most_down} down"));
    }
    let pitch = (-rise.asin() + look.1 * MOUSE_RAD).clamp(most_up, most_down);
    put3(ram, FPS_LOOK, [0, 1, 2].map(|i| heading[i] * pitch.cos() - up[i] * pitch.sin()));
    Ok(())
}

/// The turn about the up axis for the mouse's motion `look`: a positive angle turns left (counter-clockwise seen from above, as
/// the free-look camera's yaw and the moby yaws count), so the mouse turns by minus its horizontal motion.
fn mouse_yaw(look: (f64, f64)) -> f64 {
    -look.0 * MOUSE_RAD
}

fn rdf(ram: &[u8], a: u32) -> f64 {
    f32::from_bits(rd32(ram, a)) as f64
}

fn wrf(ram: &mut [u8], a: u32, x: f64) {
    ram[a as usize..a as usize + 4].copy_from_slice(&(x as f32).to_le_bytes());
}

fn v3(ram: &[u8], a: u32) -> [f64; 3] {
    [0, 4, 8].map(|k| rdf(ram, a + k))
}

fn put3(ram: &mut [u8], a: u32, v: [f64; 3]) {
    for (i, x) in v.into_iter().enumerate() {
        wrf(ram, a + 4 * i as u32, x);
    }
}

fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn unit(a: [f64; 3]) -> [f64; 3] {
    a.map(|x| x / dot(a, a).sqrt())
}

/// `v` turned by `angle` about the unit axis `k` (Rodrigues): a positive angle counter-clockwise seen from the axis's tip.
fn about(v: [f64; 3], k: [f64; 3], angle: f64) -> [f64; 3] {
    let (s, c) = angle.sin_cos();
    let (x, d) = ([k[1] * v[2] - k[2] * v[1], k[2] * v[0] - k[0] * v[2], k[0] * v[1] - k[1] * v[0]], dot(k, v));
    [0, 1, 2].map(|i| v[i] * c + x[i] * s + k[i] * d * (1.0 - c))
}

/// An angle in radians within -pi to pi.
fn wrap(a: f64) -> f64 {
    use std::f64::consts::{PI, TAU};
    (a + PI).rem_euclid(TAU) - PI
}

/// The vehicle of class `class` the hero pilots, while `ready` holds of it, as its moby and its variables, or None while he pilots
/// none (on foot) or another (the car beside the hovership; `what` names it in the errors).
fn piloted(ram: &[u8], class: u16, ready: impl Fn(&[u8], u32) -> bool, what: &str) -> Result<Option<(u32, u32)>, String> {
    let inside = |a: u32| (0x10_0000..RAM as u32 - 0x400).contains(&a);
    let moby = rd32(ram, HERO_VEHICLE);
    if rd32(ram, HERO_STATE) != HERO_PILOTS || moby == 0 {
        return Ok(None);
    }
    if !inside(moby) {
        return Err(format!("the mouse aims the {what}: the hero's vehicle is at {moby:#x}"));
    }
    if u16::from_le_bytes([ram[(moby + MOBY_CLASS) as usize], ram[(moby + MOBY_CLASS) as usize + 1]]) != class || !ready(ram, moby) {
        return Ok(None);
    }
    let vars = rd32(ram, moby + MOBY_VARS);
    if !inside(vars) {
        return Err(format!("the mouse aims the {what}: its moby {moby:#x} holds no variables ({vars:#x})"));
    }
    Ok(Some((moby, vars)))
}

/// The hovership the hero flies (`HOVERSHIP`), as its moby and its variables, or None while he flies none.
fn hovership(ram: &[u8]) -> Result<Option<(u32, u32)>, String> {
    piloted(ram, HOVERSHIP, |ram, moby| ram[(moby + MOBY_STATE) as usize] == HOVERSHIP_FLOWN, "hovership")
}

/// The plasma turret the hero mans (`TURRET`), as its moby and its variables, or None while he mans none.
fn turret(ram: &[u8]) -> Result<Option<(u32, u32)>, String> {
    piloted(ram, TURRET, |ram, moby| ram[(moby + TURRET_STATE) as usize] == TURRET_MANNED, "plasma turret")
}

/// Turns the plasma turret by the mouse's motion `look`, by angle, as the sticks turn it by rate: right turns it right (its yaw),
/// down tilts its barrel, and its camera with it, down (its pitch; the game holds that within its 30 degrees each frame).
fn turret_turn(ram: &mut [u8], (moby, vars): (u32, u32), look: (f64, f64)) {
    wrf(ram, moby + MOBY_YAW, wrap(rdf(ram, moby + MOBY_YAW) + mouse_yaw(look)));
    wrf(ram, vars + TURRET_PITCH, rdf(ram, vars + TURRET_PITCH) - look.1 * MOUSE_RAD);
}

/// Turns the hovership by the mouse's motion `look`, by angle, as the right stick turns it by rate: right turns it right, its
/// heading frame about the ground's up under it (`HOVERSHIP_UP`) or, where the ship keeps a yaw instead (`HOVERSHIP_FLAT`), its
/// yaw; the ship's velocity and chase camera follow the heading as they follow the stick's turn. Down tilts its aim, and its chase
/// camera with it, down (`HOVERSHIP_AIM`); the game holds that within its limits.
fn hovership_turn(ram: &mut [u8], (moby, vars): (u32, u32), look: (f64, f64)) {
    let yaw = mouse_yaw(look);
    if rd32(ram, vars + HOVERSHIP_FLAT) == 0 {
        let up = unit(v3(ram, vars + HOVERSHIP_UP));
        for row in [HOVERSHIP_FORWARD, HOVERSHIP_SIDE] {
            let turned = about(v3(ram, vars + row), up, yaw);
            put3(ram, vars + row, turned);
        }
    } else {
        wrf(ram, moby + MOBY_YAW, wrap(rdf(ram, moby + MOBY_YAW) + yaw));
    }
    wrf(ram, vars + HOVERSHIP_AIM, rdf(ram, vars + HOVERSHIP_AIM) + look.1 * MOUSE_RAD);
}

/// Whether the mouse aims: the keyboard and mouse in use, a story level running (not the front end, nor a vid-comic, levels 30
/// to 36, framed by their own camera), no menu up.
fn aims(ram: &[u8], menus: &crate::menus::Menus, kbm: bool) -> bool {
    let level = rd32(ram, crate::LEVEL_CURRENT);
    kbm && !matches!(level, 0 | u32::MAX) && !(30..=36).contains(&level) && !menus.menu(ram)
}

/// The hero's camera mode a device plays: the keyboard and mouse the free-look camera, lock-strafe (1) or the player's first
/// person (2); a pad the player's own option.
fn hero_mode(ram: &[u8], kbm: bool) -> u32 {
    match ram[CAMERA_SETTING as usize] as u32 {
        2 => 2,
        _ if kbm => 1,
        option => option,
    }
}

/// The level's hero_camera_set, found in RAM by its first words.
fn hero_camera_set(m: &uyart::Machine) -> Result<u32, String> {
    level_function(m, "hero_camera_set", |m, a| (0..8).all(|k| rd32(&m.ram, a + 4 * k) == HERO_CAMERA_SET_SIG[k as usize])).map_err(|e| format!("the mouse aim: {e}"))
}

/// The one address in the level overlays' range of the code in RAM (`uyart::Machine::resident_text`) where `is` finds the level
/// program's function `name`. Not every word of RAM: a level loaded over another leaves the other's code past its own end, and
/// with it a second copy (Florana loaded from Veldin: "level 2's hero_camera_set: 2 copies in RAM", which ended the game; the
/// player, 16 November 2026: "It almost always crashes when I load into my veldin save, play a bit, then try to load the
/// florana save").
fn level_function(m: &uyart::Machine, name: &str, is: impl Fn(&uyart::Machine, u32) -> bool) -> Result<u32, String> {
    let found: Vec<u32> = m.resident_text().flat_map(|(lo, hi)| (lo.max(0x0020_0000)..hi.min(0x0060_0000)).step_by(4)).filter(|&a| is(m, a)).collect();
    match found[..] {
        [f] => Ok(f),
        _ => Err(format!("level {}'s {name}: {} copies in the code in RAM", rd32(&m.ram, crate::LEVEL_CURRENT), found.len())),
    }
}

/// Asks the game for level `level` through its own `request_level_change(level, 0)`, called between fields on the runtime: the
/// front end's copy while the front end runs, else the level program's (found in RAM by its first words). It stores the level being
/// left, sets `level_next` and `level_change_request`; when the story state mapped the level to another, `level_next` is set back to
/// the level asked for.
fn request_level(m: &mut uyart::Machine, level: u32) -> Result<String, String> {
    let from = rd32(&m.ram, crate::LEVEL_CURRENT);
    let front = matches!(from, 0 | u32::MAX);
    // The main thread's gp is the main program's once its startup's SetupThread has run: before that it is 0 or the loader's
    // (the loader runs at 0x800000), and the request's gp-relative stores land outside RAM (0 - 0x6D3C: 0x1FFF92C4, seen on a busy
    // PC at field 2). level_current reads -1 as soon as the loader has unpacked the main program (its data's initial value).
    let gp = m.main_gp()?;
    if !(0x10_0000..0x80_0000).contains(&gp) {
        return Err(format!("start: the main program has not started yet (the main thread's gp is {gp:#x})"));
    }
    let sig = |m: &uyart::Machine, f: u32| (0..4).all(|k| rd32(&m.ram, f + 4 * k) == REQUEST_SIG[k as usize]);
    let f = if front {
        if !sig(m, FRONT_REQUEST) {
            return Err(format!("start: the front end's request_level_change at {FRONT_REQUEST:#x} is not in RAM"));
        }
        FRONT_REQUEST
    } else {
        // The level program's copy: the one place in its code with the signature and the two stores.
        level_function(m, "request_level_change", |m, a| sig(m, a) && stores(m, a).is_some()).map_err(|e| format!("warp: {e}"))?
    };
    let (req_off, next_off) = stores(m, f).ok_or_else(|| format!("warp: request_level_change at {f:#x} has no store of level_next and level_change_request"))?;
    let (change_request, level_next) = (gp.wrapping_add(req_off as u32), gp.wrapping_add(next_off as u32));
    m.call_between(f, &[level])?;
    if rd32(&m.ram, change_request) != 1 {
        return Err(format!("warp: request_level_change returned without setting level_change_request ({change_request:#x})"));
    }
    let mapped = rd32(&m.ram, level_next);
    if mapped != level {
        m.ram[level_next as usize..level_next as usize + 4].copy_from_slice(&level.to_le_bytes());
    }
    let mapped = if mapped != level { format!(" (the story state mapped it to {mapped})") } else { String::new() };
    Ok(if front { format!("level {level} asked for from the front end{mapped}") } else { format!("warp from level {from} to {level}{mapped}") })
}

/// request_level_change's stores of level_change_request (v0) and level_next (a1) relative to $gp, in its first 24 words.
fn stores(m: &uyart::Machine, f: u32) -> Option<(i32, i32)> {
    let (mut req, mut next) = (None, None);
    for k in 0..24 {
        let w = rd32(&m.ram, f + 4 * k);
        if w >> 26 == 0x2b && (w >> 21) & 31 == 28 {
            match (w >> 16) & 31 {
                2 => req = Some(w as u16 as i16 as i32),
                5 => next = Some(w as u16 as i16 as i32),
                _ => {}
            }
        }
    }
    Some((req?, next?))
}

/// Stops the controller's motors when the game thread ends, however it ends.
struct StopMotors(Arc<Mutex<Input>>);

impl Drop for StopMotors {
    fn drop(&mut self) {
        self.0.lock().expect("input lock").stop_vibration();
    }
}

/// A disconnected renderer reports its own result to the window.
pub(super) enum GameEnd {
    Quit,
    RendererStopped,
}

/// The game thread: input, the game's field, the frame to the renderer, paced to the console's field rate.
#[allow(clippy::too_many_arguments)]
pub(super) fn game(iso: &str, (presses, clicks, warps, mice): (&[(u64, u16, u64)], &[(u64, f32, f32, bool)], &[(u32, u64)], &[(u64, f64, f64, u64)]), (fast, mut start, control): (bool, Option<u32>, bool), input: Arc<Mutex<Input>>, tx: &SyncSender<Msg>, back: &Receiver<uyart::RamCopy>, quit: &AtomicBool, field: &AtomicU64, settings: crate::settings::Settings, profile: &str, events: &EventLoopProxy<Event>, audio: &crate::audio::Options) -> Result<GameEnd, String> {
    let _stop_motors = StopMotors(input.clone());
    // The menus as a PC game's, and the settings and bindings set in them (the profile's `bindings.txt`: `bindings.rs`); every
    // level's menu and save-message addresses (`uyafmt::menucode`).
    let bindings_file = format!("{profile}/bindings.txt");
    let mut menus = crate::menus::Menus::new(settings, crate::bindings::Bindings::load(&bindings_file)?, uyafmt::menucode::all(iso)?);
    // Every level's globals: the ties drawn farther and finer by the game's own cull (`range.rs`), and the control channel's;
    // every level's scene state (its SCENE record's word and its frame packet buffers' words: cutscene skip, below, and the tie
    // ranges' room).
    let levels = uyafmt::levelcode::all(iso)?;
    let scenes = uyafmt::scenecode::all(iso)?;
    let range = crate::range::Range::new(levels.clone(), &scenes);
    let mut warps = warps.iter().copied().collect::<Warps>();
    // A warp due while the game does not ask for levels: said once.
    let mut warp_waits = false;
    let mut menu = true;
    // The skin job's joint matrices of the last fields (`uyart::hw::SkinJoints`): a field's job skins the frame the next field
    // sends, a later one when the game misses fields, or, in a field that runs two frames, the field's own second: a frame's jobs
    // carry the last `mobies::SKIN_FIELDS` fields' (`mobies::Mobies::skin_pass` skins each field's once, those of fields the
    // renderer drew no frame of too).
    let mut skin_before: std::collections::VecDeque<(u64, std::sync::Arc<uyart::hw::SkinJoints>)> = std::collections::VecDeque::new();
    let mut m = uyart::Machine::boot(iso, uya_game::PROGRAMS, uya_game::VU0)?;
    m.iop.memcard = Some(format!("{profile}/memcard"));
    // The sound device and the engine the game's sound calls go to, before the first field.
    let mut audio = crate::audio::Audio::open(audio, iso)?;
    audio.set_hq(menus.settings.get("audio_mixing") == 1);
    audio.set_clean_reverb(menus.settings.get("reverb") == 1);
    m.iop.sound = Some(Box::new(SndModule(audio.engine(), levels.clone())));
    // The game's movies into the window when `play` attached the movie player (not with --fast unless --movies): else the game's
    // player skips each movie as it starts.
    if crate::cinema::attached() {
        m.movie = Some(movie);
    }
    let mut before = uyart::RamCopy::new();
    // Whether `before` holds the RAM at the field's start (copied at the last field's end). A field that kicks a frame is drawn
    // with the RAM at the kick (`Machine::frame_ram`), so the field before it does not copy the RAM at its end: in play every
    // field kicks one. A field that kicks none after one that did (the game opening a menu, whose picture is the 2D layer over
    // the last) is drawn with the RAM at its own end. Each copy (`uyart::Ram::copy_to`) takes only the pages the game wrote since
    // that buffer was last filled.
    let mut before_set = true;
    let (t0, mut next) = (Instant::now(), Instant::now());
    // The memory card message up, and the fields it has been up (its answer is pressed for the player, two fields down, two up).
    let (mut message, mut prompt) = (0u32, 0u64);
    let ram_at: Vec<u64> = std::env::var("UYA_RAM_AT").map(|v| v.split(',').map(|f| f.parse().expect("UYA_RAM_AT: fields")).collect()).unwrap_or_default();
    // Time per stage since the last line: input, the game's field, the jobs and RAM handed over; and when the last line was.
    let mut ns = [0u64; 3];
    let mut last_line = Instant::now();
    // The fields since the last line that ended with a thread still running, by where it was (`FieldOut::preempted`).
    let mut preempted: std::collections::HashMap<(u32, u32, u32), u64> = std::collections::HashMap::new();
    // The level's save message word as last seen (logged when it changes).
    let mut level_word = 0u32;
    // The GS's PMODE as last seen (logged when it changes: the display's own blend of the picture with the background).
    let mut pmode_was = u64::MAX;
    // A RAM buffer kept back from a frame the renderer was not ready for (the field not drawn), and the fields drawn.
    let (mut spare, mut drawn): (Vec<uyart::RamCopy>, u64) = (Vec::new(), 0);
    // The first field the renderer is offered on the plain path's pace (`play::PACE`): one field in that many after the last it
    // took.
    let mut offer_from = 0u64;
    let mut opening = crate::replay::Opening::new();
    // The image transfers into GS memory of the fields and frames the renderer did not get since the last it did, oldest first
    // (`Frame::uploads_before`): a level's load sends the GS what the space scene samples while the renderer takes few of its
    // fields (fast loading runs it unpaced).
    let mut pending: Vec<uyart::hw::GsUpload> = Vec::new();
    // --control: the channel, and the renderer's own picture written to a file (its `shot`).
    let mut control = match control {
        true => Some(crate::control::Control::stdin(levels.clone())),
        false => None,
    };
    // The main program (the moby walk's), for the control channel's `until pause`.
    // The main program, for walking jobs the renderer does not get (`read_back`) and for the control channel's `until pause`.
    let boot = crate::boot_image(iso)?;
    // A frame the renderer was too busy to take is walked for its read-back (`main_read_back`) on a thread of its own, not on the
    // game's core: the walk of a frame (several ms on this PC with the other cores busy) made a field
    // with a dropped picture overrun its 16.7 ms, so a renderer that fell behind slowed the game as well (the v0.1.4 player's
    // i7-13700K: a fifth to a third of the pictures dropped and 53 to 57 fields a second). It takes the frame's jobs and RAM
    // buffer and gives back the buffer to the game thread, and the pages to the renderer (`ReadBack::Later`): the frame the game
    // hands the renderer next carries the pages' place, in order, and the renderer waits for them (the game did, on a slow CPU:
    // 352 fields of a Steam Deck's play.log waited over 5 ms for the walk, 5.5 s in all).
    let (to_read_back, read_back_rx) = std::sync::mpsc::channel::<(crate::jobs::Kicked, Option<crate::jobs::Kicked>, uyart::RamCopy, std::sync::mpsc::Sender<Result<Vec<u32>, String>>)>();
    let (read_back_tx, read_backs) = std::sync::mpsc::channel::<uyart::RamCopy>();
    let walker_boot = boot.clone();
    std::thread::Builder::new()
        .name("uya read-back".into())
        .spawn(move || {
            for (jobs, earlier, ram, pages_tx) in read_back_rx {
                // The frames before the field's last (`Frame::earlier`) first, then the last's own.
                let pages = earlier
                    .map_or(Ok(Vec::new()), |k| k.into_frame(&ram).map(|fj| main_read_back(&fj, &walker_boot)))
                    .and_then(|mut first| jobs.into_frame(&ram).map(|fj| first.extend(main_read_back(&fj, &walker_boot))).map(|()| first));
                // The pages go to the renderer itself (`ReadBack::Later`); a renderer that has stopped needs none.
                let _ = pages_tx.send(pages);
                // The buffer goes back whether or not the game is still there: the loop ends when the game closes `to_read_back`, after
                // the walks queued, so every frame handed over gets its pages (or its error).
                let _ = read_back_tx.send(ram);
            }
        })
        .map_err(|e| format!("play: the read-back thread: {e}"))?;
    let ctl_boot = match control {
        Some(_) => Some(&*boot),
        None => None,
    };
    // Cutscene skip (PLAN 10): every level's scene state (`scenes`, above), the profile's seen cutscenes, and the in-engine
    // cutscene playing.
    // A cutscene's SCENE block, unpacked out of the frame packets' reach (`scenespace`).
    crate::scenespace::install(&scenes);
    crate::seen::open(profile)?;
    let mut scene: Option<crate::seen::Cutscene> = None;
    // Fast loading: the field and the time a level change started, while it runs unpaced.
    let mut loading: Option<(u64, Instant)> = None;
    // The mouse aim: the device in use at the last field (the keyboard and mouse or a pad) and the player's camera option, and a
    // change of either in play waiting for the hero's camera to be set up for it (the options menu sets the hero's camera to the
    // option as written, which the keyboard and mouse play as `hero_mode` says); the level's hero_camera_set once found.
    let mut kbm_was = true;
    let mut option_was: Option<u8> = None;
    let mut aim_pending = false;
    let mut camera_set: Option<(u32, u32)> = None;
    // The tracking gains as the game set them, and as last written (`FPS_TRACK`).
    let mut track: Option<([u32; 2], [u32; 2])> = None;
    // The quick-select ring: a click took its slot, Triangle held off until Q is let go, Circle until the button is.
    let (mut ring_taken, mut ring_circle) = (false, false);
    // The quick-select ring's second ring turned on by the mouse wheel (below).
    let mut ring_two = false;
    // Select held in the last field: a press, not a hold, opens the update notice's page (below).
    let mut select_was = false;
    // The main frame's pages read back in jobs the renderer did not get (`main_read_back`), for the next frame it draws.
    let mut read_back: Vec<ReadBack> = Vec::new();
    // Whether a new game's camera invert options have been set NORMAL (`CAMERA_INVERT_V`).
    let mut camera_normal = false;
    let shot_tx = tx.clone();
    let mut shot = move |path: &str| -> Result<(), String> {
        let (rtx, rrx) = std::sync::mpsc::channel();
        shot_tx.send(Msg::Shot(path.into(), rtx)).map_err(|_| "play: the renderer stopped")?;
        rrx.recv().map_err(|_| "play: the renderer stopped")?
    };
    for f in 1u64.. {
        if quit.load(Ordering::SeqCst) {
            return Ok(GameEnd::Quit);
        }
        field.store(f, Ordering::SeqCst);
        // The field's start: where the presenter places its picture on the display's timeline (`play.rs`).
        let at = Instant::now();
        // --control: commands until one runs this field.
        let mut ctl = None;
        if let Some(c) = control.as_mut() {
            let before = menus.settings;
            match c.field(&mut crate::control::State { field: f, cpu: &mut RtGame(&mut m, &mut warps, &mut menus, f), menu, world: true, shot: &mut shot }) {
                crate::control::Step::Quit => return Ok(GameEnd::Quit),
                crate::control::Step::Run(cf) => ctl = Some(cf),
            }
            // A `set` reaches the renderer as a change on the settings page does (not saved: the profile's file stays as it was).
            if menus.settings != before && tx.send(Msg::Settings(menus.settings)).is_err() {
                return Ok(GameEnd::RendererStopped);
            }
        }
        // --start: from the front end as soon as the main program runs it, with its request_level_change in RAM (the first fields
        // are the boot's: `request_level` says when).
        if let Some(level) = start.filter(|_| matches!(rd32(&m.ram, crate::LEVEL_CURRENT), 0 | u32::MAX)) {
            match request_level(&mut m, level) {
                Ok(done) => {
                    println!("play: field {f}: {done}, {:.1} s", t0.elapsed().as_secs_f64());
                    start = None;
                }
                Err(e) if f % 60 == 0 => println!("play: field {f}: {e}"),
                Err(_) => {}
            }
        }
        // --warp: between two fields, through the game's own level change, at the first field from the one asked for in which the
        // game itself asks for levels (`Menus::asks_levels`: in play, not in a cutscene, a menu or the ship).
        while let Some(&(level, _)) = warps.front().filter(|w| w.1 < f) {
            if !menus.asks_levels(&m.ram[..RAM]) {
                if !warp_waits {
                    println!("play: field {f}: the warp to {level} waits for play (the game's mode is {:?})", menus.game_mode(&m.ram[..RAM]));
                    warp_waits = true;
                }
                break;
            }
            let done = request_level(&mut m, level)?;
            println!("play: field {f}: {done}");
            warps.pop_front();
            warp_waits = false;
        }
        let t = Instant::now();
        let answer = match message {
            MC_CREATE if prompt / 2 % 2 == 1 => MC_CREATE_YES,
            MC_CONTINUE if prompt / 2 % 2 == 1 => MC_CONTINUE_YES,
            LEVEL_SAVING if prompt / 2 % 2 == 1 => crate::input::CROSS,
            _ => 0,
        };
        let (mut pointer, mut pad, presses, pad_kind) = {
            let mut i = input.lock().expect("input lock");
            i.bindings = menus.bindings;
            i.controller = ctl.as_ref().map_or(0, |c| c.controller);
            i.controller_sticks = ctl.as_ref().map_or([0x80; 4], |c| c.controller_sticks);
            // --mouse: the scripted motion, as the window's raw mouse motion of the field.
            for &(_, dx, dy, _) in mice.iter().filter(|m| (m.0..m.0 + m.3).contains(&f)) {
                let mut k = i.kbm.lock().expect("input lock");
                k.motion.0 += dx;
                k.motion.1 += dy;
            }
            if let Some(cf) = &ctl {
                let mut k = i.kbm.lock().expect("input lock");
                k.motion.0 += cf.mouse.0;
                k.motion.1 += cf.mouse.1;
            }
            i.camera = menus.settings.camera();
            // The mouse aim: the control channel's `look` is a pad's right stick.
            let kbm = i.last == crate::input::Device::Keyboard && !ctl.as_ref().is_some_and(|c| c.look.is_some());
            let aim = aims(&m.ram[..RAM], &menus, kbm);
            // The quick-select ring held open: the mouse points at its slots (`input::RING_REACH`), not at the camera.
            i.ring = kbm && menus.game_mode(&m.ram[..RAM]) == Some(QUICK_RING);
            let (mode, mut follow, mut ship, mut gun) = (rd32(&m.ram, HERO_CAMERA_MODE), None, None, None);
            let steers = aim && !i.ring && menus.in_play(&m.ram[..RAM]);
            if steers && mode == 0 {
                let level = rd32(&m.ram, crate::LEVEL_CURRENT) as usize;
                let g = levels.iter().find(|g| g.level == level).ok_or_else(|| format!("the mouse turns the follow camera: no globals for level {level}"))?;
                follow = follow_block(&m.ram[..RAM], g.camera)?.map(|b| (g.camera, b));
                ship = hovership(&m.ram[..RAM])?;
                gun = turret(&m.ram[..RAM])?;
            }
            i.direct = steers && (matches!(mode, 1 | 2) || follow.is_some() || ship.is_some() || gun.is_some());
            // The option read as lock-strafe for the mouse's free-look camera, unless the player's is first person (read as written).
            uyart::set_aim(aim && hero_mode(&m.ram[..RAM], true) == 1);
            let option = m.ram[CAMERA_SETTING as usize];
            if kbm != kbm_was || option_was.is_some_and(|o| o != option) {
                aim_pending = true;
                kbm_was = kbm;
            }
            option_was = Some(option);
            let at = (i.pointer(), i.field(crate::pad_at(presses, f) | answer, menu));
            // The right stick's camera speed on the game's own option; the keyboard and mouse turn by the mouse's (`Camera`).
            uyart::set_camera_speed(if i.last == crate::input::Device::Keyboard { 1.0 } else { menus.settings.stick_speed() });
            // The mouse aim: the mouse turns the hero's camera itself (to the right for a move right, down for a move down): the
            // plasma turret the hero mans, the follow camera's arm, the hovership, or the free-look camera's look.
            if let (true, Some(gun)) = (i.look != (0.0, 0.0), gun.filter(|_| i.direct)) {
                turret_turn(&mut m.ram[..RAM], gun, i.look);
            } else if let (true, Some((gc, block))) = (i.look != (0.0, 0.0), follow.filter(|_| i.direct)) {
                follow_turn(&mut m.ram[..RAM], gc, block, i.look);
            } else if let (true, Some(ship)) = (i.look != (0.0, 0.0), ship.filter(|_| i.direct)) {
                hovership_turn(&mut m.ram[..RAM], ship, i.look);
            } else if i.direct && i.look != (0.0, 0.0) {
                fps_turn(&mut m.ram[..RAM], i.look)?;
            }
            (at.0, at.1, i.presses.clone(), i.pad_kind())
        };
        // The mouse aim: the device changed in play, so the hero's camera is set up for it (`hero_mode`: the free-look camera for
        // the keyboard and mouse, the player's own option for a pad), as the game's options do.
        // LOCK-ON CAMERA PULL: the free-look camera's tracking gains, the game's own times the setting (`FPS_TRACK`); at 100%
        // what is written is what the game set.
        if !m.front_end() {
            let now = [rd32(&m.ram, FPS_TRACK), rd32(&m.ram, FPS_TRACK + 4)];
            let own = match track {
                Some((own, written)) if written == now => own,
                _ => now,
            };
            let pull = menus.settings.lock_pull();
            let written = own.map(|g| (f32::from_bits(g) * pull).to_bits());
            for (k, w) in written.iter().enumerate() {
                let a = FPS_TRACK as usize + 4 * k;
                m.ram[a..a + 4].copy_from_slice(&w.to_le_bytes());
            }
            track = Some((own, written));
        } else {
            track = None;
        }
        if aim_pending && menus.in_play(&m.ram[..RAM]) {
            let level = rd32(&m.ram, crate::LEVEL_CURRENT);
            let set = match camera_set {
                Some((l, a)) if l == level => a,
                _ => {
                    let a = hero_camera_set(&m)?;
                    camera_set = Some((level, a));
                    a
                }
            };
            let mode = hero_mode(&m.ram[..RAM], kbm_was);
            m.call_between(set, &[mode])?;
            println!("play: field {f}: the {} plays: the hero's camera set to {mode}", if kbm_was { "keyboard and mouse" } else { "pad" });
            aim_pending = false;
        }
        // The --click and --hover script: the cursor where it was last put, the left button (Cross in the menus) pressed for the
        // field of a click.
        if let Some(&(at, u, v, click)) = clicks.iter().rev().find(|c| c.0 <= f) {
            pointer = crate::menus::Pointer { at: Some((u, v)), moved: at == f, click: click && at == f, down: click && at == f, wheel: 0 };
            if click && at == f {
                pad.buttons |= crate::input::CROSS;
            }
        }
        // --control: its buttons and pointer for this field.
        if let Some(cf) = &ctl {
            pad.buttons |= cf.buttons;
            if let Some([x, y]) = cf.stick {
                pad.sticks[2] = x;
                pad.sticks[3] = y;
            }
            // `look`: the right stick as a pad's, with the right stick's camera settings.
            if let Some([x, y]) = cf.look {
                let p = crate::input::Pad { sticks: [x, y, 0x80, 0x80], ..crate::input::CENTRE }.invert_right(menus.settings.camera().stick_invert);
                pad.sticks[0] = p.sticks[0];
                pad.sticks[1] = p.sticks[1];
                uyart::set_camera_speed(menus.settings.stick_speed());
            }
            if let Some(at) = cf.pointer {
                pointer = crate::menus::Pointer { at: Some(at), moved: cf.moved, click: cf.click, down: cf.click, wheel: cf.wheel };
                if cf.click {
                    pad.buttons |= crate::input::CROSS;
                }
            }
        }
        // The quick-select ring: a click takes the slot pointed at, as letting go of Q does: the game sees Triangle let go until Q
        // is, and no Circle (no shot) until the button is (the ring closes at once and the button may still be down).
        if menus.game_mode(&m.ram[..RAM]) == Some(QUICK_RING) && pointer.click && pad.buttons & crate::input::TRIANGLE != 0 {
            (ring_taken, ring_circle) = (true, true);
        }
        if ring_taken {
            ring_taken = pad.buttons & crate::input::TRIANGLE != 0;
            pad.buttons &= !crate::input::TRIANGLE;
        }
        if ring_circle {
            ring_circle = pad.buttons & crate::input::CIRCLE != 0;
            pad.buttons &= !crate::input::CIRCLE;
        }
        // The ring's second ring by the mouse wheel: a notch turns it on, another off again (the player, 19 November 2026: "there
        // is no way to switch the the secondary quick select screen on keyboard and mouse"). The game shows the second ring while
        // R2 is held (quick_select_ring_update reads pad_button_for(8), R1 moved to R2 in the lock-strafe layout the keyboard and
        // mouse play), so while it is on R2 is held for the game; the R2 key (CROUCH) still does it held. Off when the ring closes.
        if menus.game_mode(&m.ram[..RAM]) == Some(QUICK_RING) {
            if pointer.wheel != 0 {
                ring_two = !ring_two;
            }
            if ring_two {
                pad.buttons |= crate::input::R2;
            }
        } else {
            ring_two = false;
        }
        // The answers the last frame drawn offers (boxes: `front.rs`), unless that frame is old.
        let answers = match input.lock().expect("input lock").answers() {
            (at, a) if f.saturating_sub(at) <= 4 => a,
            _ => Vec::new(),
        };
        // The update notice (`update.rs`): on the main menu while a newer release is known, its plate, lit under the pointer; a click
        // on it or a press of Select opens the release's page. The plate names it: with the keyboard in use, the key the player's
        // bindings give Select (Tab by default); with a controller, SELECT, every controller's (the player, 27 November 2026: "make
        // it select every controller has that"). The mouse's click there is the plate's alone: the game sees neither the click nor the Cross the menus
        // make of the mouse button (it would choose the item highlighted).
        let press = match input.lock().expect("input lock").prompts() {
            crate::input::Device::Keyboard => match menus.bindings.shown(crate::input::SELECT) {
                Some(k) => format!("CLICK OR PRESS {} TO DOWNLOAD", k.label()),
                None => "CLICK TO DOWNLOAD".to_string(),
            },
            _ => "PRESS SELECT TO DOWNLOAD".to_string(),
        };
        let notice = crate::update::plate(menus.main_menu(&m.ram[..RAM]), pointer.at, press);
        let select = pad.buttons & crate::input::SELECT != 0;
        if let Some(p) = &notice {
            if (p.lit && pointer.click) || (select && !select_was) {
                crate::update::open();
            }
            if p.lit && (pointer.click || pointer.down) {
                pad.buttons &= !crate::input::CROSS;
                (pointer.click, pointer.down) = (false, false);
            }
        }
        select_was = select;
        input.lock().expect("input lock").kbm.lock().expect("input lock").notice = notice;
        menus.main_menu_items(&mut m.ram[..RAM], m.iop.has_save());
        // A new profile on a Steam Deck: the STEAM DECK preset (`play::DECK_PRESET`); on another integrated GPU: RESOLUTION 720P
        // (`play::INTEGRATED_720`). Either as the player's change would be.
        let deck = crate::play::DECK_PRESET.swap(false, Ordering::Relaxed);
        let integrated = crate::play::INTEGRATED_720.swap(false, Ordering::Relaxed);
        let picked = (deck || integrated).then(|| {
            let mut s = menus.settings;
            if deck {
                s.set_preset(crate::settings::STEAM_DECK);
            } else {
                s.values[crate::settings::index("resolution")] = crate::settings::HEIGHTS.iter().position(|&h| h == 720).expect("720 among the heights") as u8;
            }
            menus.settings = s;
            s
        });
        if let Some(s) = menus.before(&mut m.ram[..RAM], pointer, &mut pad, &answers, &presses, pad_kind).or(picked) {
            println!("play: field {f}: settings {s}");
            s.save(&format!("{profile}/settings.txt"))?;
            audio.set_hq(s.get("audio_mixing") == 1);
            audio.set_clean_reverb(s.get("reverb") == 1);
            let _ = events.send_event(Event::Settings(s));
            if tx.send(Msg::Settings(s)).is_err() {
                return Ok(GameEnd::RendererStopped);
            }
        }
        // The bindings the player changed, applied from the next field (`Input::bindings`) and saved.
        if let Some(b) = menus.take_bindings() {
            b.save(&bindings_file)?;
            println!("play: field {f}: bindings saved");
        }
        // The menus' sound for a highlight the pointer moved, or a choice on the port's own rows (`Menus::take_sound`): the game's
        // own play_ui_sound(id, 0, 0), between fields (it only fills a sound slot, which the game's sound code plays).
        if let (Some(id), Some(f)) = (menus.take_sound(), menus.ui_sound(&m.ram[..RAM])) {
            m.call_between(f, &[id])?;
        }
        let playing = menus.in_play(&m.ram[..RAM]);
        let cutscene = menus.game_mode(&m.ram[..RAM]) == Some(CUTSCENE_MODE);
        // The port's ranges this field's culls apply as they read (`range.rs`).
        range.publish(&m.ram[..RAM], playing, cutscene).map_err(|e| format!("play: field {f}: {e}"))?;
        if let Some(s) = crate::scenespace::before() {
            println!("play: field {f}: {s}");
        }
        if m.hw.gs[0] != pmode_was {
            pmode_was = m.hw.gs[0];
            println!("play: field {f}: PMODE {pmode_was:#x} (EN {}, ALP {:#x}), BGCOLOR {:#x}", pmode_was & 3, pmode_was >> 8 & 0xff, m.hw.gs[14]);
        }
        // A level's menu keeps its lists where the game lays them out (`uycpu::Host::menu`).
        uyart::set_menu(menus.menu(&m.ram[..RAM]));
        // The field of view setting in play, the game's own view elsewhere (`Menus::in_play`), from this field's first view on. A
        // level's menu keeps the factor the field before it had: the pause and the screens of its family (the galactic map) hold
        // the frame's projection (program 6's matrix, by which the renderer places the 2D layer: `effects::Projection::ndc`) at
        // the last field's while the game still makes the view's tangents each field (Veldin's 0x1E78C0, the native camera's), and
        // the frame's projection follows the tangents a field late, so a factor changed by a menu's mode put the two apart: at
        // FIELD OF VIEW 110 the pause menu and the galactic map were drawn 1.67 times their size, past the screen's edges, the
        // world behind the pause at the game's own view (report 155269, v0.1.7: "Menu size is tied to FOV: normal at default,
        // bigger at 90, massive at 110"), and the field after the pause or a vendor the 2D layer was drawn at 0.6 times its size.
        if !menus.level_menu(&m.ram[..RAM]) {
            uyart::set_view_fov(if menus.in_play(&m.ram[..RAM]) { menus.settings.fov_factor() } else { 1.0 });
        }
        ns[0] += t.elapsed().as_nanos() as u64;
        // Cutscene skip: an in-engine cutscene (the game's mode 2) not yet seen, with AFTER FIRST VIEWING, hears no button, so
        // nothing skips it (the game's own test, func_L01_004B66E0 +0x1C0: any of 0x9FF newly pressed, or Start); it is seen
        // when the mode leaves 2.
        crate::seen::set_first_through(menus.settings.get("cutscene_skip") == 1);
        let level = rd32(&m.ram, crate::LEVEL_CURRENT);
        let now_scene = match (menus.game_mode(&m.ram[..RAM]), scenes.iter().find(|g| g.level as u32 == level)) {
            (Some(CUTSCENE_MODE), Some(g)) => Some(crate::seen::Cutscene::Scene { level, record: rd32(&m.ram, g.scene_index) }),
            _ => None,
        };
        if now_scene != scene {
            if let Some(c) = scene {
                crate::seen::saw(c)?;
                println!("play: field {f}: cutscene {c:?} ended");
            }
            if let Some(c) = now_scene {
                println!("play: field {f}: cutscene {c:?}, {}", if crate::seen::may_skip(c) { "may be skipped" } else { "plays through (not seen yet)" });
            }
            scene = now_scene;
        }
        if scene.is_some_and(|c| !crate::seen::may_skip(c)) {
            pad.buttons = 0;
        }
        // Fast loading: a level change runs unpaced (`Menus::level_change`): from the request (a travel, the front end's NEW GAME or
        // LOAD GAME, a warp) to the new level's first field, about 400 fields from Veldin to Florana, in which the game's code takes
        // 1.6 ms a field (PLAN 10): the game does the same, sooner; a picture is drawn when the renderer is free and the sound made
        // meanwhile is not played (`audio.rs`: what does not fit the ring is dropped).
        let changing = menus.settings.get("fast_loading") == 1 && menus.level_change(&m.ram[..RAM]);
        match (changing, loading) {
            (true, None) => loading = Some((f, Instant::now())),
            (false, Some((f0, t0))) => {
                println!("play: field {f}: a level change ran unpaced: {} fields in {:.2} s (at the game's pace {:.2} s)", f - f0, t0.elapsed().as_secs_f64(), (f - f0) as f64 / 59.94);
                loading = None;
            }
            _ => {}
        }
        let unpaced = fast || loading.is_some();
        // The game's own 16:9 option is held off: it crops the picture top and bottom (view_projection_setup divides the vertical
        // view by 4/3), while the port draws the picture at the screen's shape itself (WIDESCREEN, `settings.rs`), and the
        // option's row shows the port's setting instead (`menus.rs`). A save made with it on loads it on.
        if m.ram[WIDESCREEN_BYTE] != 0 {
            m.ram[WIDESCREEN_BYTE] = 0;
        }
        // A new game's camera NORMAL, not inverted (`CAMERA_INVERT_V`): once, when the main program's own options are in RAM.
        if !camera_normal && new_game_camera(&m.ram) {
            for k in 0..3 {
                for a in [CAMERA_INVERT_V + CAMERA_ROW * k, CAMERA_INVERT_H + CAMERA_ROW * k] {
                    m.ram[a..a + 4].fill(0);
                }
            }
            camera_normal = true;
            println!("play: field {f}: a new game's camera NORMAL (UP/DOWN and LEFT/RIGHT MOVEMENT not inverted)");
        }
        let t = Instant::now();
        let mut parts = FieldParts { before: t.duration_since(at).as_secs_f64() * 1e3, ..FieldParts::default() };
        let out = m.field(pad.report()).map_err(|e| format!("play: field {f}: {e}"))?;
        // The motors the game set this field (scePadSetActDirect), to the controller in use.
        let rumble = m.iop.pad.rumble;
        input.lock().expect("input lock").vibrate(f, rumble.small, rumble.large);
        let s = Instant::now();
        audio.field()?;
        parts.sound = ms_since(s);
        if let Some(p) = out.preempted {
            *preempted.entry(p).or_default() += 1;
        }
        // The field's last frame is drawn with the RAM as it stood at its first kick, the state its lists were built from
        // (`uyart::hw`'s kick); a field with no frame kicked keeps the RAM at its start.
        if out.kicked {
            std::mem::swap(&mut before, &mut m.frame_ram);
        } else if !before_set {
            let s = Instant::now();
            m.ram.copy_to(&mut before)?;
            parts.copy = ms_since(s);
        }
        if out.earlier > 0 {
            println!("play: field {f}: {} jobs of an earlier frame in the field, its last frame drawn", out.earlier);
        }
        // A main-frame read-back in the frames before the field's last (the game saving the picture shown: a pause's first
        // frame), which the renderer does not get: given with the next frame it draws (`read_back`).
        // The walk is the frame's own thread's (`play::walk_ahead`) when the frame is handed over (the frame's RAM is `before`),
        // else the read-back thread's, or the game's own when neither can take it (below): it took a Steam Deck's game thread
        // 15 to 22 ms in each of 142 fields (2.9 s in 1.6 minutes' play).
        let mut earlier = (out.earlier > 0).then(|| crate::jobs::Kicked::new(f, out.earlier_jobs, Vec::new()));
        // The transfers of the frames before the field's last, and the last's own.
        let mut uploads = out.uploads;
        let own = uploads.split_off(uploads.partition_point(|u| u.job < out.earlier));
        pending.extend(uploads);
        let ee_ms = t.elapsed().as_secs_f64() * 1e3;
        crate::play::diag_fold(&crate::play::DIAG_GAME, ee_ms);
        // The culls' opening for the frames to come, from the camera's turn, and the one the field's frame was culled with
        // (`replay::Opening`).
        let camera = match rd32(&m.ram, crate::LEVEL_CURRENT) {
            0 | u32::MAX => None,
            level => levels.iter().find(|g| g.level as u32 == level).and_then(|g| crate::native::camera_in(&m.ram[..RAM], g.view_camera, g.tangents).ok()),
        };
        let cull_open = opening.field(f, out.kicked, camera);
        ns[1] += t.elapsed().as_nanos() as u64;
        let lines = menus.lines(&m.ram[..RAM]);
        let tab_bar = menus.tab_bar(&m.ram[..RAM]);
        input.lock().expect("input lock").kbm.lock().expect("input lock").tab_bar = tab_bar;
        let now = menus.menu(&m.ram[..RAM]);
        if now != menu {
            menu = now;
            let _ = events.send_event(Event::Menu(menu));
        }
        let t = Instant::now();
        skin_before.push_back((f, std::sync::Arc::new(out.skin)));
        if skin_before.len() > crate::mobies::SKIN_FIELDS as usize {
            skin_before.pop_front();
        }
        // The field's jobs, its frame's draw lists still in the frame's RAM copy (`before`): built from it where they are walked.
        let jobs = crate::jobs::Kicked::new(f, out.jobs, skin_before.iter().cloned().collect());
        // --control: whether this field ends the running command (then its frame is drawn before the answer). An `until pause`
        // also asks whether the field's jobs carry a world frame, as the renderer does.
        let settle = match control.as_mut() {
            Some(c) => {
                let world = match (c.wants_world(), &ctl_boot) {
                    (true, Some(boot)) => {
                        let jobs = jobs.frame(&before)?;
                        crate::mobies::walk(&jobs, boot, true, None).or_else(|_| crate::mobies::walk(&jobs, boot, false, None)).is_ok_and(|w| w.has_runs() || w.ran.iter().any(|&r| r))
                    }
                    _ => true,
                };
                c.ran(&mut crate::control::State { field: f, cpu: &mut RtGame(&mut m, &mut warps, &mut menus, f), menu, world, shot: &mut shot })
            }
            None => false,
        };
        // The memory card messages, the front end's and a pause's SAVE screen's while it checks the card: answered for the player
        // and never shown (`play::MC_MESSAGE`). A message hidden in the front end stays the front end's until it goes, while the
        // front end's program is in RAM: LOAD GAME's "Loading Data" (23) is still up when the save it reads names its level
        // (level_current, some 110 fields before the box goes), and those fields' frames were shown, the box over the slots, in
        // the place and shape of the arrival's space scene that a level being entered gives a front end's frame (`play.rs`,
        // `render_screen_walked`'s fill): the whole screen zoomed in for some two seconds after a save was clicked.
        let front_end = matches!(rd32(&m.ram, crate::LEVEL_CURRENT), 0 | u32::MAX) || (m.front_end() && MC_HIDDEN.contains(&message));
        let now = if front_end || menus.save_state(&m.ram[..RAM]).is_some_and(|s| s >= SAVE_CARD) {
            rd32(&m.ram, MC_MESSAGE)
        } else {
            match menus.save_words(&m.ram[..RAM]) {
                Some((message, frames)) => {
                    let word = rd32(&m.ram, message);
                    if word != level_word {
                        println!("play: field {f}: the level's save message word {word}");
                        level_word = word;
                    }
                    if word == LEVEL_AUTOSAVE {
                        let n = rd32(&m.ram, frames).max(121);
                        m.ram[frames as usize..frames as usize + 4].copy_from_slice(&n.to_le_bytes());
                        LEVEL_SAVING
                    } else {
                        0
                    }
                }
                None => 0,
            }
        };
        if now != message {
            println!("play: field {f}: memory card message {now}");
        }
        prompt = if now == message { prompt + 1 } else { 0 };
        message = now;
        // The control channel's `dump DIR`: this field's RAM and jobs into DIR.
        let dump_dir = control.as_mut().and_then(|c| c.take_dump());
        if ram_at.contains(&f) || dump_dir.is_some() {
            let dir = dump_dir.map_or(String::new(), |d| format!("{d}/"));
            // The RAM the renderer draws the field's jobs with (the frame below): as it stood when the field began, the state
            // the EE built the chain from (RAM after the field is a field on, and its tie list names records the chain did not send);
            // in a field of more than one frame, as it stood when the last frame's lists were kicked.
            std::fs::write(format!("{dir}ram{f:05}.bin"), &before[..]).map_err(|e| format!("play: RAM dump: {e}"))?;
            // The field's jobs beside it, as `frames --ram-dir` writes them: `uya native` redraws the field from the two.
            jobs.frame(&before)?.write(&format!("{dir}jobs{f:05}.bin"))?;
            println!("play: field {f}: RAM written to {dir}, {:.1} s", t0.elapsed().as_secs_f64());
        }
        if MC_HIDDEN.contains(&message) || message == LEVEL_SAVING {
            // The memory card message is not shown: the window keeps the picture before it.
            pending.extend(own);
            if let Some(k) = earlier.take() {
                read_back.push(ReadBack::Pages(main_read_back(&k.into_frame(&before)?, &boot)));
            }
            m.ram.copy_to(&mut before)?;
            before_set = true;
            next = Instant::now();
            continue;
        }
        // The read-back thread's finished walks: their RAM buffers spare (the pages go to the renderer itself).
        while let Ok(ram) = read_backs.try_recv() {
            spare.push(ram);
        }
        // Whether the renderer is offered this field: on the plain path's pace (`play::PACE`, one field in N where the PC cannot
        // draw every one: a steady 30, 20 or 15 pictures a second), the fields between pass as fields the renderer was too busy
        // for do; a field it could not take is followed by the next, not by the next on the pace. A control command's last field
        // is always offered. A field that sends the GS nothing (no jobs, no uploads: the renderer draws nothing for it and the
        // picture shown stays, `play::walk_ahead`) is not the pace's field: the next one that does is. A game that takes more than
        // a field a frame draws on every other field, and on one field in 2 or 4 the pace could fall on the empty ones the whole
        // time: a Steam Deck's game thread at 17 to 19 ms a field showed 2 to 5 pictures a second at one field in 4 and 3 at one in
        // 3, its frame builder and GPU keeping 15 and 20 (public issue #11, v0.2.10).
        let offered = settle || (f >= offer_from && !(jobs.is_empty() && own.is_empty()));
        // A free RAM buffer for the frame: only one at hand, paced or not (the renderer busy: the field is not drawn, and the game
        // does not wait for a renderer a frame late: it drops a picture, not game time). The game waits for a renderer held on one
        // frame for more than two fields (a level's load, a long build: `play::renderer_held`) for a field it offers, as on a
        // loading screen, and a control command's last field waits: its answer comes once its frame is drawn.
        let buffer = match spare.pop() {
            Some(b) => Some(b),
            None if settle || (offered && crate::play::renderer_held()) => {
                parts.held = true;
                let s = Instant::now();
                let b = match back.recv() {
                    Ok(b) => Some(b),
                    Err(_) => return Ok(GameEnd::RendererStopped),
                };
                parts.buffer = ms_since(s);
                b
            }
            None => match back.try_recv() {
                Ok(b) => Some(b),
                Err(std::sync::mpsc::TryRecvError::Empty) => None,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => return Ok(GameEnd::RendererStopped),
            },
        };
        match buffer {
            None => {
                let s = Instant::now();
                pending.extend(own);
                if let Some(k) = earlier.take() {
                    read_back.push(ReadBack::Pages(main_read_back(&k.into_frame(&before)?, &boot)));
                }
                read_back.push(ReadBack::Pages(main_read_back(&jobs.into_frame(&before)?, &boot)));
                m.ram.copy_to(&mut before)?;
                before_set = true;
                parts.dropped = ms_since(s);
            }
            Some(mut now) => {
                // The pages of the frames the read-back thread still holds go with this one as theirs to come (`ReadBack::Later`):
                // the renderer waits for them, not the game.
                // The next field's start, needed only if it kicks no frame (`before_set`).
                before_set = !out.kicked;
                if before_set {
                    m.ram.copy_to(&mut now)?;
                }
                let ram = std::mem::replace(&mut before, now);
                let prompts = input.lock().expect("input lock").prompts();
                let msg = Msg::Field(Frame { field: f, at, ram, jobs, earlier: earlier.take().map(|k| (k, boot.clone())), read_back: std::mem::take(&mut read_back), uploads_before: std::mem::take(&mut pending), uploads: own, front_end: m.front_end(), prompts, menu, lines, pointer: pointer.at, bindings: menus.bindings, open: cull_open });
                let pace = u64::from(crate::play::PACE.load(Ordering::Relaxed));
                if !settle {
                    // A field off the pace goes the way of one the renderer was too busy for (its read-back walked on the read-back
                    // thread, its uploads carried to the next frame drawn).
                    let sent = if offered { tx.try_send(msg) } else { Err(std::sync::mpsc::TrySendError::Full(msg)) };
                    match sent {
                        Ok(()) => {
                            drawn += 1;
                            offer_from = f + pace;
                        }
                        Err(std::sync::mpsc::TrySendError::Full(msg)) if offered && crate::play::renderer_held() => {
                            parts.held = true;
                            let s = Instant::now();
                            if tx.send(msg).is_err() {
                                return Ok(GameEnd::RendererStopped);
                            }
                            parts.send = ms_since(s);
                            drawn += 1;
                            offer_from = f + pace;
                        }
                        Err(std::sync::mpsc::TrySendError::Full(Msg::Field(fr))) => {
                            read_back = fr.read_back;
                            let (pages_tx, pages_rx) = std::sync::mpsc::channel();
                            to_read_back.send((fr.jobs, fr.earlier.map(|(k, _)| k), fr.ram, pages_tx)).map_err(|_| "play: the read-back thread stopped")?;
                            read_back.push(ReadBack::Later(pages_rx));
                            pending = fr.uploads_before;
                            pending.extend(fr.uploads);
                        }
                        Err(_) => return Ok(GameEnd::RendererStopped),
                    }
                } else if tx.send(msg).is_err() {
                    return Ok(GameEnd::RendererStopped);
                } else {
                    offer_from = f + pace;
                }
                // A control command's last field: answered once its frame is drawn.
                if settle {
                    let (rtx, rrx) = std::sync::mpsc::channel();
                    if tx.send(Msg::Drawn(rtx)).is_err() || rrx.recv().is_err() {
                        return Ok(GameEnd::RendererStopped);
                    }
                }
            }
        }
        if crate::play::frame_times() { println!("frame stages: game {f} EE {ee_ms:.3} handover {:.3}{}", t.elapsed().as_secs_f64() * 1e3, if settle { " settle" } else { "" }); }
        ns[2] += t.elapsed().as_nanos() as u64;
        parts.hand_over = ms_since(t);
        // A field the loop took more than `SLOW_FIELD_MS` over, as the sound counts its "fields over 25 ms": where its time went,
        // and which of the process's threads ran meanwhile (`sampler::busy`). Not a field in which a movie played: the game's
        // movie player holds its field for the movie's length (the intro's after a quit to the front end).
        let took = ms_since(at);
        if took > SLOW_FIELD_MS && !unpaced && !out.waits.service {
            slow_field(f, took, &parts, &out.waits, out.preempted);
            #[cfg(windows)]
            crate::sampler::busy(f, at, Instant::now());
        }
        if f % 300 == 0 {
            let ms = |n: u64| n as f64 / 1e6 / 300.0;
            let busy: u64 = preempted.values().sum();
            let p = m.take_prof();
            let (vu0, dma, copy) = (p.vu0, p.dma, p.copy);
            // The shares as ms a field (of the EE's), and counts a field.
            let (ee, field) = (ms(ns[1]), |n: u64| n as f64 / 300.0);
            const CHANNELS: [&str; 10] = ["VIF0", "VIF1", "GIF", "from IPU", "to IPU", "SIF0", "SIF1", "SIF2", "from SPR", "to SPR"];
            let kicks: Vec<String> = p.kicks.iter().zip(CHANNELS).filter(|(k, _)| k.0 > 0).map(|((n, s), name)| format!("{name} {:.1} ({:.2} ms)", field(*n), s * ee)).collect();
            let progs: Vec<String> = p.vu0_progs.iter().map(|(name, n, s)| format!("{name} {:.1} ({:.2} ms)", field(*n), s * ee)).collect();
            // Each kick's own work once (a kick an end handler makes inside another is not in that one's), and the end handlers' game
            // code apart (`uyart::hw::kick_timed`).
            let costs = format!("; a field: DMA kicks {}, the DMA end handlers' game code in them {:.2} ms; VU0 microprogram runs {}; turns passed between the game's threads and the host {:.1} ({:.2} ms from a turn given to its thread running)", if kicks.is_empty() { "none".into() } else { kicks.join(", ") }, p.handlers * ee, if progs.is_empty() { "none".into() } else { progs.join(", ") }, field(p.turns.0), p.turns.1 * ee);
            let waits = SND_WAITS.each_ref().map(|a| a.swap(0, Ordering::Relaxed));
            let costs = format!("{costs}; the game's sound calls {:.1} ({:.2} ms waiting for the mixer's hold on the sound engine, at most {:.2} ms)", field(waits[0]), ms(waits[1]), waits[2] as f64 / 1e6);
            let costs = match uyart::hw::kick_check() {
                Some([chains, differ, streams, events]) => format!("{costs}; UYA_KICK_CHECK: {chains} chains built both ways, {differ} differ; the GS events of {streams} VIF1 kicks found both ways, {events} differ"),
                None => costs,
            };
            let copied = m.ram.take_copied() as f64 / 300.0 / (1 << 20) as f64;
            let top = preempted.iter().max_by_key(|e| e.1).map(|((t, pc, ra), n)| format!(", most at thread {t} {pc:08x} (ra {ra:08x}) {n}")).unwrap_or_default();
            let shown = format!(", {drawn} of the last 300 drawn");
            let recent = 300.0 / last_line.elapsed().as_secs_f64();
            last_line = Instant::now();
            println!("play: field {f}, {:.1} s: {:.1} fields a second, the last 300 at {recent:.2}; ms per field: input {:.2}, EE {:.1}, hand-over {:.1}{shown} (the port's runtime); of the EE's time VU0 microprograms {:.0} %, DMA kicks {:.0} % (of them the frames' RAM copies {:.1} %, {copied:.1} MB a field copied in all); fields that ended with a thread running {busy}{top}; {}{costs}", t0.elapsed().as_secs_f64(), f as f64 / t0.elapsed().as_secs_f64(), ms(ns[0]), ms(ns[1]), ms(ns[2]), vu0 * 100.0, dma * 100.0, copy * 100.0, m.k.summary());
            ns = [0; 3];
            drawn = 0;
            preempted.clear();
        }
        if unpaced {
            next = Instant::now();
            continue;
        }
        // At most one field per 1/59.94 s; a field that runs late is not made up by running the next ones early.
        next += FIELD;
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        } else {
            next = now;
        }
    }
    unreachable!("the field loop returns")
}

/// A field the loop took longer than this over (ms), as the sound counts its "fields over 25 ms" (`audio::SLOW_MS`), gets a line
/// saying where its time went (`slow_field`).
const SLOW_FIELD_MS: f64 = 25.0;

/// The ms since `s`.
fn ms_since(s: Instant) -> f64 {
    s.elapsed().as_secs_f64() * 1e3
}

/// Where one of the loop's fields went (ms) besides the game's own field (`uyart::machine::FieldWaits`), for `slow_field`.
#[derive(Default)]
struct FieldParts {
    /// From the field's start to the game's field: the input, a control command, the field's settings.
    before: f64,
    /// The sound engine's field, the RAM copied for a field that kicked no frame.
    sound: f64,
    copy: f64,
    /// The hand-over in all; of it the wait for a RAM buffer from a renderer held on a frame, the wait to hand the frame to a held renderer, and the read-back walk and RAM copy of a field the renderer was too
    /// busy for (no buffer); whether the renderer was held.
    hand_over: f64,
    buffer: f64,
    send: f64,
    dropped: f64,
    held: bool,
}

/// The line for field `f`, which the loop took `took` ms over: the game's field (`w`: its time past its deadline, with the
/// thread it found running, the turns' waits from given to running, the RAM copies and the waits for the GS events' walk),
/// then the loop's other parts (`p`). A stall then says whether the game's code ran long, its threads waited to run, or the
/// loop waited for the renderer.
fn slow_field(f: u64, took: f64, p: &FieldParts, w: &uyart::machine::FieldWaits, running: Option<(u32, u32, u32)>) {
    let running = running.map_or(String::new(), |(t, pc, ra)| format!(", thread {t} running at {pc:08x} (ra {ra:08x})"));
    println!(
        "play: field {f}: {took:.1} ms: before the game's field {:.1}; the game's field {:.1} ({:.1} past its deadline{running}; {} turns waited {:.2} ms from given to running, at most {:.2}; RAM copies {:.2}; the GS events' walk waited for {:.2}); the sound {:.1}; the RAM copy {:.1}; the hand-over {:.1} (a RAM buffer waited for {:.1}, the held renderer {:.1}, a field not drawn walked and copied {:.1}; the renderer {})",
        p.before, w.ms, w.past_deadline, w.turns, w.turn_wait, w.turn_wait_max, w.ram_copy, w.walk_wait, p.sound, p.copy, p.hand_over, p.buffer, p.send, p.dropped, if p.held { "held" } else { "not held" }
    );
}

/// A frame's read-back pages (`main_read_back`), in the order of the frames they came from: walked already, or walked on the
/// read-back thread, which hands them to the renderer (`resolve`) so the game thread never waits for that walk.
pub(crate) enum ReadBack {
    Pages(Vec<u32>),
    Failed(String),
    Later(std::sync::mpsc::Receiver<Result<Vec<u32>, String>>),
}

/// The pages of `parts`, in order; waits for any walk the read-back thread has not finished.
pub(crate) fn resolve(parts: Vec<ReadBack>) -> Result<Vec<u32>, String> {
    let mut pages = Vec::new();
    for part in parts {
        match part {
            ReadBack::Pages(p) => pages.extend(p),
            ReadBack::Failed(e) => return Err(e),
            ReadBack::Later(rx) => pages.extend(rx.recv().map_err(|_| "play: the read-back thread stopped".to_string())??),
        }
    }
    Ok(pages)
}

/// The main frame's pages that `jobs` read back before their first primitive (`mobies::Transfer`, TRXDIR 1 at index 0: the game
/// keeping the picture shown, which it puts back under a pause's menus). The renderer grabs its picture shown for them
/// (`native::Native::render`); jobs it does not get (an earlier frame in a field, a field it could not take) carry them to the
/// next frame it draws. Jobs the walk cannot read read back nothing.
pub(crate) fn main_read_back(jobs: &crate::jobs::FrameJobs, boot: &uyafmt::boot::Boot) -> Vec<u32> {
    let Ok(w) = crate::mobies::walk(jobs, boot, false, None) else { return Vec::new() };
    w.transfers.iter().filter(|t| t.dir == 1 && t.index == 0).filter_map(|t| t.main_pages().ok()).flatten().collect()
}
