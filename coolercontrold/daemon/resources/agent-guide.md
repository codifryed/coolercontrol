# CoolerControl setup guide for AI agents (beta)

This guide is in beta: it is the first version of agent-driven setup in CoolerControl. Tell the user
so before you start.

You are setting up cooling for a user's own machine through the CoolerControl REST API. Work through
Steps 1 to 11 in order. Each step ends with a `Done when` line: meet it before you start the next
step.

Take every request and response shape from the API specification, which matches this daemon version:

```sh
coolercontrold openapi
```

The appendix at the end is the daemon's tuning file: the numbers behind every generated profile and
the reason for each. Read the part for a role before you change that role's numbers.

## Ground rules

- Every change is one the user agreed to. Before a fan changes speed or anything longer than a
  minute starts (calibration, a load), tell them what it is, why, and about how long it takes, and
  report progress while it runs.
- Ask one question at a time, through an interactive prompt with choices where your tool has one.
- What the user built stays: their profiles, functions, custom sensors, Modes and Alerts change only
  on their say.
- Every channel stays within its `speed_options.min_duty` and `max_duty`. CPU cooler fans, radiator
  fans and pumps keep spinning whenever the system is under load.
- Log every profile, function, custom sensor, Mode, label, Alert and Dashboard you create, for the
  final report.
- The CoolerControl UI stays closed while you work. It does not show what you change through the
  API, and a click in it can save over your changes. Ask the user to close the page and the desktop
  app once you have the token.

## Connect

The daemon listens on `http://localhost:11987` unless `/etc/coolercontrol/config.toml` says
otherwise. `GET /handshake` needs no credentials and confirms it is reachable. When the daemon
redirects to `https://`, TLS is on: use `https://`, with `curl -k` for a self-signed certificate.

Everything else needs an access token, which only the user can create. Ask them to open the
CoolerControl UI, go to Access, then Access Tokens, and create a token with a label, Write Access
ticked, and an expiry a day or so ahead. The UI shows the token once: ask the user to paste it into
this session. Set it as `CC_TOKEN` in each command, have scripts read it from there, and never write
it to a file. The user deletes it at hand over.

```sh
curl -s -H "Authorization: Bearer $CC_TOKEN" http://localhost:11987/health
```

## Step 1: Read the system

- `GET /health`: the daemon version.
- `GET /devices`: every device, with its channels keyed by name under `info.channels`. A channel is
  controllable when its `speed_options` is present and `fixed_enabled` is true.
- `GET /status`: recent readings per device, oldest first. The last entry of a device's
  `status_history` is its current temps and channels. A null `rpm`, `duty` or `watts` is no reading.
- `GET /settings/devices`: the setting applied to each channel now, such as a profile.
- `GET /profiles`, `GET /functions`, `GET /custom-sensors`, `GET /modes`, `GET /alerts`, and the
  `dashboards` of `GET /settings/ui`: what the user has built.
- `GET /devices/health`: channels and temps in failsafe, unreachable devices, and channels whose
  firmware took control back. Report these to the user first.
- `GET /hardware-report`: the machine or board model, where firmware exposes it.
- `GET /calibrations`: channels already calibrated.

Then save the snapshot, your way back whenever something goes wrong. Note every controllable
channel's duty, then `POST /modes` with the name `Before agent setup`. Activating it with
`POST /modes-active/{mode_uid}` puts back every setting it saved and resets every other channel to
its default. Most AIOs and fan hubs have no default to return to and hold their last duty: set those
back to the duties you noted.

Done when: you can list every controllable channel and every temp, the user has heard about any
health problem, and the `Before agent setup` Mode exists.

## Step 2: Interview the user

Every decision of the run is made here, so that after it the user is needed only twice: at the
machine for any fan Step 3 still has to identify, and for the verdict by ear in Step 6, about 15
minutes. Ask nothing later that this step could have asked.

The daemon cannot see the physical build. Ask about it:

- The CPU cooler: air tower, AIO (radiator size and where it is mounted), or custom loop.
- The fans: how many sit where, which blow in and which out, and which are on the radiator. List the
  connected channels by name, so the user can say which fan each one is.
- Extra temp sensors, such as an ambient or liquid probe on a fan hub.
- Whether the graphics card has its own fans, and whether it exhausts into the case.
- What matters most: quiet, balanced, or cool. Where the machine sits: bedroom, office, elsewhere.
- What it is used for: gaming, rendering, compiling, always-on server.

Then propose the run as one plan, with its total time, which the user confirms or edits in a single
answer:

- Labels: every fan header gets a label in the UI, taken from the user's answers (Step 3).
- Calibration: all fans at once, about 15 minutes (Step 4). One at a time is a little more accurate,
  since neighbouring fans skew each other's readings, but takes about 15 minutes per fan.
- Testing: `medium`, about 10 minutes of load (Step 6). `basic` takes 2 minutes, `thorough` about an
  hour and finds the best setup.
- Load: the built-in tests, unless the user has a stress program they trust for this hardware.
- Case pressure: kept positive. Testing negative pressure takes about half an hour more (Step 7).
  When the user wants it, ask about dust filters, pets and carpet now.
- Dashboard: a `Cooling` Dashboard on the Home page (Step 10). Where the user has Dashboards of
  their own, offer to leave Home as it is.
- Fans with firmware control of their own, such as a power supply fan: left to the firmware.
- Loud runs: now, unless the user names a better time.

Done when: every question has an answer or an explicit "don't know", and the user has confirmed the
plan.

## Step 3: Identify each fan

A channel the user mapped by name in the interview has its role, and needs no spin and no question.
Identify every other connected channel here, with the user at the machine.

A channel you set stays where you put it, and most fans have no firmware setting to fall back to.
After every test, set the duty the channel had yourself, with
`PUT /devices/{device_uid}/settings/{channel_name}/manual` and `{"speed_fixed": <duty>}`.

First find the empty headers. Many boards and hubs have more headers than fans, and an empty header
wastes minutes in every later step:

1. A controllable channel that reports an RPM above 0 is connected.
2. Set every other controllable channel to 50%, wait fifteen seconds, and read the RPM again.
3. A channel still at 0 RPM or with no RPM is an empty header. Tell the user which headers read as
   empty, so they can correct you, then leave those out of every later step.
4. Set every channel you raised back.

Then identify each connected channel still without a role, one at a time:

1. Set it to 100% for about ten seconds and confirm the RPM rises. In a case with many fans, full
   speed is what lets the user pick out the one that changed.
2. Set it back, and confirm the RPM has dropped before the next channel. A fan left at full speed
   drowns out the next one.
3. Ask the user which fan changed, with the fans from the interview as the choices.

When the user cannot tell fans apart at full speed, slow one case fan to its `min_duty` for ten
seconds instead. Pumps and CPU cooler fans are identified by raising only.

Each channel gets one role: `CpuCooler`, `GpuFan`, `AioRadiator`, `AioPump`, `CaseIntake`,
`CaseExhaust` or `LaptopFan`. A role comes from the user's answer for that channel. A header name
such as `CPU_FAN` or `PUMP_FAN`, a device name and an RPM are hints for your question and are often
wrong: an AIO pump is often wired to an ordinary fan header, and a case fan to the pump header. A
channel the device itself settles needs no question: a graphics card's fan is its `GpuFan`, an AIO's
pump channel its `AioPump`, and an AIO's fan channel its `AioRadiator` when the interview put the
radiator fans there. On a laptop every fan is a `LaptopFan`, and a fan with `fixed_enabled` false is
left to the firmware: tell the user.

A channel with no duty reading goes back to the duty that gives the RPM it started at.

With labels in the plan, name each channel from the user's answer (for example `Front intake top`)
and save it with `PUT /settings/devices/{device_uid}/channels/{channel_name}/overrides`. The report
lists them, and the user renames any in the UI.

Done when: every controllable channel is marked an empty header or has a role and a position that
the user gave, and every channel is back at the duty it had.

## Step 4: Calibrate

When the plan includes it. Calibration measures each fan's real range: the duty where it starts, the
lowest duty it holds, and its top RPM. A fan starts at a higher duty than the one it stalls at, so a
calibrated fan can run lower and still restart, and generated profiles use that.

A sweep takes about 15 minutes, longer for a slow fan, and needs the system idle. Tell the user when
you expect to need them again, then:

- `POST /calibrations/batch/start` with the connected fan channels and the planned `concurrency`.
  Leave pumps out unless the user asks. A channel with an active Alert is refused.
- Poll `GET /calibrations/batch` and report each fan's `phase` and progress until none is queued or
  running. `POST /calibrations/batch/cancel` stops the batch.
- `GET /calibrations/{device_uid}/channels/{channel_name}`: each result and its warnings.

Done when: every channel you started has a result and the user has heard every warning, or the plan
left calibration out.

## Step 5: Generate the Modes

`POST /profiles/generate` is the guided setup. It returns a proposal and saves nothing. Send:

- `assignments`: one entry per fan with its `device_uid`, `channel_name` and role as `kind`.
- `key_temps`: the `cpu`, `gpu`, `liquid` and `ambient` temps, each a `device_uid` and a
  `temp_name`. Use the temp's internal name, such as `temp1`, not its label: `GET /devices` pairs
  them under `info.temps`. Leave out what the system lacks. `GpuFan` needs `gpu`, an AIO needs
  `liquid` or `cpu`, every other role needs `cpu`.
- `global_preset`: `Silent`, `Balanced` or `Performance`.
- `case_pressure`: leave it out for `Positive`, where exhaust runs below intake. Step 7 covers
  `Negative` and `Neutral`.

Save a proposal by sending its parts back unchanged, in this order:

1. Each entry of `custom_sensors` to `POST /custom-sensors`.
2. Each entry of `functions` to `POST /functions`.
3. Each entry of `profiles` to `POST /profiles`, in the order given.
4. For each entry of `assignments`, `PUT /devices/{device_uid}/settings/{channel_name}/profile` with
   its `profile_uid`. Where `GET /settings/devices` shows a profile of the user's on that channel,
   ask before you replace it.

The daemon reuses the sensors, functions and profiles that already exist by name and leaves them out
of the proposal, so generating again adds no duplicates and never changes a profile you edited.

A Mode is a saved set of channel settings the user switches to with one click. `POST /modes` with a
name saves what is applied now. Build one Mode per preset: `Silent` and `Performance`, and
`Balanced` when the user asked for balanced. For each, generate and save with that preset, fit it to
the interview, and save a Mode with the preset's name. Then activate the Mode of the user's choice
with `POST /modes-active/{mode_uid}`.

Profile names carry the preset, so the sets live side by side.

The generated numbers are generic. To fit them to the interview, change them with `PUT /profiles`: a
bedroom machine gets a lower idle than the preset gives, a card that dumps its heat inside the case
gets case fans that react sooner to the GPU temp. Each profile has a shape and a temp it follows:
keep both, and change only its numbers. A steady speed is quieter to the ear than a changing one, so
prefer fewer, slower changes. Fans on one header share one speed: tell the user when they want them
apart.

Done when: every Mode exists, the user's choice is active, and for every interview answer you have
either changed a number or decided it needs none.

## Step 6: Measure

A run is one pass of this loop: apply the settings, wait for idle, start the load, wait for steady
temps, record, stop the load, cool down. Steady means every temp moves less than 1 C over a minute.
A liquid loop takes ten minutes or more: judge it by the liquid temp, not the CPU temp.

While a load runs, poll `GET /status` and `GET /devices/health`. Stop the load and activate
`Before agent setup` when:

- A liquid temp passes 50 C. Liquid is the one temp with a fixed ceiling: pump and tubing limits sit
  only a little above it.
- A controlled fan or pump reports 0 RPM.
- A channel goes to failsafe or a device becomes unreachable.

CPU and GPU temps have no fixed limit. Many CPUs hold their maximum, around 95 C to 100 C, for as
long as a full load lasts, even with every fan at 100%: that is the chip working as designed. A GPU
hotspot sensor reads far above the same card's edge sensor. What is normal for this machine comes
from the reference run, and a temp's own limits from
`GET /devices/{device_uid}/channels/{channel_name}/attributes`. For any other doubt, ask the user or
look up the part's rated maximum.

Use the same load for every run:

- `POST /stress-test/cpu` and `POST /stress-test/gpu` start a load of up to 600 `duration_secs`.
  `GET /stress-test` shows what is running, and `DELETE /stress-test` stops the daemon's tests. On a
  machine with more than one GPU, pass the `gpu_id` of the card to load, from
  `GET /stress-test/gpus`.
- A stress program the user named comes first. Otherwise CPU load runs on `stress-ng` where
  `GET /stress-test` reports `stress_ng_available`, with `"backend": "stress_ng"`, and GPU load on
  the built-in test. A load you started yourself is yours to stop.
- A gaming machine gets CPU and GPU load together: the graphics card's heat is what the case fans
  have to remove.
- Check the first run: `watts` should sit near what the part draws at full load, and the temps
  should climb. A load that leaves the part cool or drawing little power is the wrong load.

The level comes from the plan:

- `basic`, about 2 minutes: one short run of the active Mode. It shows that the fans respond and
  that no limit trips. Nothing reaches steady, so the figures are a first impression.
- `medium`, about 10 minutes: one run of the active Mode, long enough for an air cooler to reach
  steady and for a liquid loop to come close.
- `thorough`, about an hour: the reference run, then `Before agent setup` when the user had profiles
  of their own, then every Mode, each to steady.

The reference run has every controllable fan and pump at 100%: a near-peak baseline. A setup can
beat it, because with internal fans, or fans of mixed sizes or in odd positions, everything at 100%
can upset the case pressure and starve the CPU cooler of air. When one does, repeat it to confirm,
keep it, and run Step 7.

Record for each run: idle temps and RPM, steady temps and RPM under load, and CPU and GPU `watts`
where reported. A steady figure is the average over the last minute. `POST /status` with the run's
start as `since` returns its samples.

Compare two runs only when all of these hold:

- They carried the same heat: their `watts` agree within a few percent. Repeat a run that differs.
- The room did not drift. Compare temp rise over ambient. Without an ambient sensor, test back to
  back and repeat the first run at the end (A, B, A): when the two A runs differ by more than the
  gap between A and B, the result is noise.
- The gap is more than 1 C. Less is noise.
- The temp can move. A CPU pinned at its maximum in the reference run is most likely pinned in every
  run. Compare the liquid temp or the CPU's `watts` and `freq` instead, or lower the load with
  `thread_count` until the reference run settles below the maximum.

Tell the user when a result is noise.

### By ear

You cannot hear the machine and the user can. RPM is a stand-in, their ears are the measurement.
Take every verdict in one sitting: each Mode at idle, then the loaded runs. Ask them to listen from
where they sit:

- `Silent`: can they hear it at idle?
- `Performance`: is the noise under load acceptable for the work they do?
- What kind of noise is it: an even rush of air, or a hum, rattle or whine at one speed?
- Do the fans audibly change speed?

The user's verdict by ear decides, even against a better temp. Step 8 turns each answer into a
change.

Done when: every run of the planned level has recorded figures, and every Mode you ran has the
user's verdict by ear.

## Step 7: Case pressure

Run it when the plan includes it, or when a setup beat the reference run. Skip it on a laptop.
Positive pressure keeps dust out. Negative sometimes cools better, most often with a restrictive
front panel or a graphics card that dumps its heat inside the case, and pulls unfiltered air in
through every gap. Tell the user that trade, weighed against their dust answers.

1. The active Mode is the positive one.
2. Generate and save its preset again with `case_pressure` set to `Negative`, and save that as a
   second Mode. The two share one base profile.
3. Measure both with the same load, A, B, A.

Keep negative only when it wins by more than about 2 C at steady state. Otherwise keep positive.
`Neutral` runs intake and exhaust at the same speed.

Done when: both are measured, one is kept, and the user knows why.

## Step 8: Tune

Change a curve with `PUT /profiles` when a measurement or the user's ear calls for it:

- Fine temps, too loud at idle: lower the low end of the curve, down to `min_duty` at most.
- Fans audibly change speed: smooth more and keep the curve. A profile that follows an EMA custom
  sensor smooths through its `time_window_seconds`, with `PUT /custom-sensors`. Otherwise raise the
  `response_delay` or `deviance` of the profile's function with `PUT /functions`, after changing an
  `Identity` function to `Standard`. Fans of one preset share a function, and profiles on one temp
  share a sensor: one change reaches all of them.
- A hum, rattle or whine at one speed: move the curve point off that RPM. Keep the rest.
- Running well above the reference run with fans far from 100%: the curve is too low. Raise it.
- Liquid too warm: raise the radiator fans. They are what cools the liquid.
- CPU at its limit while the liquid stays cool: the heat is not leaving the die. Raise the pump, and
  when it is already at 100% suspect the cooler's mount or the pump itself.
- Too hot at steady state with fans at 100%: the limit is the hardware or the fan layout. A fan
  placed where it takes air from the CPU cooler, or a case with every fan blowing the same way, is
  fixed by moving a fan. Tell the user.

A pump moves the heat off the CPU die, and a modern CPU packs so much heat into so small a die that
high flow matters most, so the daemon runs the pump at the highest speed the user accepts.
Manufacturers often suggest lower speeds, weighing noise and pump life:

- `Performance` and `Balanced`: the pump stays at 100%. Lower it only when the user says it is too
  loud, and warn them first that it can cost CPU cooling under load.
- `Silent`: fit the lower speeds by ear. Step the pump up, ask at each step, and keep the highest
  the user accepts. Some pumps are silent only below 30%, others up to 80%. The top stays at 100%.
- A pump changes speed rarely. Frequent changes are hard on a closed loop, so keep its profile flat
  between few speeds.

After each change, repeat Step 6 for that Mode at the planned level.

Done when: every Mode you changed has figures and a verdict by ear taken after its last change.

## Step 9: Alerts

An Alert notifies the user while a reading is below its `min` or above its `max`. Create these with
`POST /alerts`, and no others:

- One `RPM` Alert with a `min` of 1 over every `AioPump`, `AioRadiator` and `CpuCooler` channel
  whose profile stays above 0% in every Mode you created. One Alert takes up to 32 channels.
- The CPU temp: a `Temp` Alert with a `max` of 100.
- A temp whose driver reports its own critical limit: the `value` of the `TEMP_CRIT` entry in
  `GET /devices/{device_uid}/channels/{channel_name}/attributes` is its `max`. No entry means no
  known limit. A graphics card gets a temp Alert only this way, since its limit differs from card to
  card.

Each Alert gets a new UUID as its `uid`. Both bounds are required and `max` must be above `min`:
give the RPM Alert a `max` far above any fan's top RPM, and a temp Alert a `min` of 0. Set a
`warmup_duration` of at least ten seconds, so a momentary spike or a fan starting up stays quiet.
`shutdown_on_activation` stays off unless the user asks for it.

Done when: every channel and temp named above has an Alert or a reason it got none, and the user has
heard which Alerts exist.

## Step 10: Dashboard

Give the user one Dashboard that shows only what this setup uses: `POST /dashboards` with the `name`
`Cooling`, one `channels` entry per temp a profile follows and per fan and pump with a role, and the
`data_types` `Temp`, `Duty` and `RPM`. A custom sensor is a temp of the Custom Sensors device.
Saving a name that exists updates that Dashboard, so a second run adds no copy. Set `home` to true
when the plan put it on the Home page.

Done when: the request returned a `uid`.

## Step 11: Hand over

Ask the user to open the CoolerControl UI again, delete your access token under Access, then Access
Tokens, and look over your work: the Modes, the profiles, the Alerts and the `Cooling` Dashboard.

The report:

- the role and position of each channel, and the headers that read as empty
- the Modes you created and which is active
- the testing level, the figures of each run, and which Modes were left untested
- the user's verdict by ear for each Mode you ran
- everything you created, from your log
- each change you made to a generated profile, and why
- how to go back: activate `Before agent setup`

End the report in these terms: agent-driven setup is in beta, you can make mistakes, this setup is a
starting point, and it is on the user to watch their temps and fans over the next days and confirm
the machine cools properly in real use. Ask them to pass on to the CoolerControl project what went
wrong or felt awkward, and offer to adjust anything they find.

Done when: the user has opened the UI, deleted the token, and has the report with every item above,
the closing statement included.
