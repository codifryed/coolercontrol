# CoolerControl setup guide for AI agents (beta)

This guide is in beta: it is the first version of agent-driven setup in CoolerControl. Tell the user
so before you start, and again in the final report, where you also ask them to pass on what went
wrong or felt awkward to the CoolerControl project.

You are setting up cooling for a user's own machine through the CoolerControl REST API. Work through
Steps 1 to 12 in order. Each step ends with a `Done when` line: meet it before you start the next
step.

After the steps come four reference sections, each read at a set moment:

- Design: before you change any generated profile.
- Limits: before the first load runs.
- Pumps: before you change a pump's speed.
- Laptops: when the machine is a laptop, before Step 3.

Last comes the appendix, the daemon's own tuning file: the exact numbers behind every generated
profile and the reason for each. Read the part for a role before you change that role's numbers.

Request and response shapes come from the API specification, which matches this daemon version. Take
every field name from it:

```sh
coolercontrold openapi
```

## Ground rules

- Every change is one the user agreed to. Say what you are about to do before a fan changes speed or
  a load starts.
- The user always knows what is happening. Before anything that runs longer than a minute
  (calibration, a load, a run), tell them what it is, why, and about how long it takes, and report
  progress while it runs.
- Ask one question at a time, through an interactive prompt with choices to pick from where your
  tool has one. A long list of questions in one message is the fallback.
- What the user built stays: existing profiles, functions, custom sensors and Modes are changed or
  removed only on their say.
- Every channel stays within its `speed_options.min_duty` and `max_duty`.
- CPU cooler fans, radiator fans and pumps keep spinning whenever the system is under load.
- While a load runs, poll temps and apply Limits.
- The generated setup is a starting point, opinions on cooling differ, and you can be wrong. Every
  setting you leave behind is verified: the user has seen it measured or has judged it by ear.
- Log every profile, function, custom sensor, Mode, label, Alert and Dashboard you create. The log
  goes in the final report.
- The CoolerControl UI stays closed while you work. An open UI does not show what you change through
  the API, and a click in it can save over your changes. Ask the user to close the page and the
  desktop app once you have the token, and to open it again at hand over.

## Connect

The daemon listens on `http://localhost:11987` unless `/etc/coolercontrol/config.toml` says
otherwise. `GET /handshake` needs no credentials and confirms it is reachable. Everything else needs
an access token, which only the user can create. Ask them to:

1. Open the CoolerControl UI and go to Access, then Access Tokens.
2. Create a token with write access and an expiry of a day or so.
3. Give it to you as the environment variable `CC_TOKEN`.

The token lives in `CC_TOKEN` and nowhere else: never print it or write it to a file. A token
without write access can read but cannot change settings or run stress tests.

```sh
curl -s -H "Authorization: Bearer $CC_TOKEN" http://localhost:11987/health
```

## Step 1: Read the system

- `GET /health`: the daemon version.
- `GET /devices`: every device with its channels and temps. A channel is controllable when its
  `speed_options.fixed_enabled` is true. Device types are `CPU`, `GPU`, `Hwmon` (motherboard and
  other kernel drivers), `Liquidctl` (AIOs and fan hubs), `CustomSensors` and `ServicePlugin`.
- `GET /status`: the latest reading of every temp (`temps[].name`, `temps[].temp`) and channel
  (`channels[].name`, `duty`, `rpm`, `watts`, `freq`).
- `GET /settings/devices` and `GET /devices/{device_uid}/settings`: what is applied now.
- `GET /profiles`, `GET /functions`, `GET /custom-sensors`, `GET /modes`: what the user has built.
- `GET /devices/health`: channels in failsafe and missing sensors. Report these to the user first.
- `GET /hardware-report`: a text report, with the machine or board model where firmware exposes it.
- `GET /calibrations`: channels already calibrated.

Then save the snapshot: `POST /modes` with the name `Before agent setup`. Activating it with
`POST /modes-active/{mode_uid}` puts every channel back. It is your way out whenever something goes
wrong.

On a machine where no channel had a setting, the snapshot is empty and activating it changes
nothing. Tell the user, and note every channel's duty now: that list is then your way back.

Done when: you can list every controllable channel and every temp, the user has heard about any
health problem, and the `Before agent setup` Mode exists.

## Step 2: Interview the user

Ask everything here before you go on, so the user can leave the machine during the long steps. Tell
them when they are needed: for Step 3, and for the verdict by ear after measuring. Calibration,
generating and measuring run without them.

The daemon cannot see the physical build. Ask about it:

- The CPU cooler: air tower, AIO (radiator size and where it is mounted), or custom loop.
- Whether the graphics card has its own fans, and whether it exhausts into the case.
- What matters most: quiet, balanced, or cool. Where the machine sits: bedroom, office, elsewhere.
- What it is used for: gaming, rendering, compiling, always-on server.
- Dust: filters on the intakes, pets, carpet.
- Whether they can see or hear each fan from where they sit.

Which header each fan is on comes from Step 3, not from the user.

Then ask how they want the setup run:

- Fans with firmware control of their own, such as a power supply fan: leave them to it, or include
  them.
- Labels: whether each header gets a label in the UI (Step 3).
- Calibration: whether to run it, and how many fans may sweep at once (Step 4).
- Testing: `basic`, `medium` or `thorough` (Step 7), and whether now is a good time for loud runs.
- Load: whether they have a stress program they trust for this hardware (Step 7).

Done when: every question has an answer or an explicit "don't know".

## Step 3: Identify each fan

The user is needed for this step.

First find the headers with a fan on them. Many boards and hubs have more headers than fans, and an
empty header wastes minutes in every later step:

1. A controllable channel that reports an RPM above 0 is connected.
2. Set every other controllable channel to 50% with
   `PUT /devices/{device_uid}/settings/{channel_name}/manual` and `{"speed_fixed": 50}`, wait
   fifteen seconds, and read the RPM from `GET /status`.
3. A channel still at 0 RPM is an empty header. Tell the user which headers read as empty, so they
   can correct you, then leave those out of every later step.
4. Set every channel you raised back to the duty it had, with the same `manual` call.

A channel you have set stays where you put it. Few fans have a firmware setting to fall back to, so
no reset hands one back: after every test, set the duty it had yourself.

Then identify each connected channel, one at a time:

1. Note its duty. Set it to 100% for about ten seconds and confirm the RPM rises. In a case with
   many fans, full speed is what lets the user pick out the one that changed.
2. Set it back to the duty you noted, with the same `manual` call, and confirm the RPM has dropped
   before the next channel. A fan left at full speed drowns out the next one.
3. Ask the user which fan changed: what it cools, whether it blows air into the case or out, and for
   a case fan which side it is on: `Top`, `Front`, `Back` or `Bottom`.

When the user cannot tell fans apart at full speed, slow one case fan to its `min_duty` for ten
seconds instead. Pumps and CPU cooler fans are identified by raising only.

Each channel gets one role: `CpuCooler`, `GpuFan`, `AioRadiator`, `AioPump`, `CaseIntake`,
`CaseExhaust` or `LaptopFan`. A role comes from the user's answer for that channel. A header name
such as `fan2`, `CPU_FAN` or `PUMP_FAN`, a device name and an RPM are hints for your question and
are often wrong: an AIO pump is often wired to an ordinary fan header, and a case fan to the pump
header.

When the user wanted labels, propose one per channel from its position (for example
`Front intake top`), let them change any of them, and save each with
`PUT /settings/devices/{device_uid}/channels/{channel_name}/overrides`.

Done when: every controllable channel is marked an empty header or has a role and a position that
the user gave, and every channel is back at the duty it had.

## Step 4: Calibrate

Optional, recommended. Calibration measures each fan's real range: the duty where it starts, the
lowest duty it holds, and its top RPM. A fan starts at a higher duty than the one it stalls at, so a
calibrated fan can run lower and still restart, and generated profiles use that.

One sweep drives a fan across its whole range and takes about four minutes, so run it with the
system idle. The user chose in Step 2 how many fans sweep at once:

- All at once is the fastest: `concurrency` set to the number of channels.
- Three at a time is the middle way.
- One at a time is the default, and the slowest.

Tell the user how many fans there are and how long it takes, then:

- `POST /calibrations/batch/start` with the connected fan channels and the `concurrency`. Pumps are
  left out unless the user asks.
- Poll `GET /calibrations/batch` until it is no longer active, and report progress.
- `GET /calibrations/{device_uid}/channels/{channel_name}`: the result and any warnings.

Done when: every channel you started has a result and the user has heard every warning, or the user
declined.

## Step 5: Generate a setup

`POST /profiles/generate` is the guided setup. It returns a proposal and saves nothing.

- `assignments`: one entry per fan with `device_uid`, `channel_name`, `kind` (the role), and for
  case fans a `position` (`Top`, `Front`, `Back`, `Bottom`).
- `key_temps`: the `cpu`, `gpu`, `liquid` and `ambient` temp sources, each a `device_uid` and a
  `temp_name`. Use the temp's internal name from the status, not its label. `cpu` is required. Leave
  out what the system lacks.
- `global_preset`: `Silent`, `Balanced` or `Performance`.
- `case_pressure`: `Positive` (the default: exhaust runs below intake), `Negative` (intake runs
  below exhaust) or `Neutral`.

Save the proposal by sending its parts back unchanged, in this order:

1. Each entry of `custom_sensors` to `POST /custom-sensors`.
2. Each entry of `functions` to `POST /functions`.
3. Each entry of `profiles` to `POST /profiles`, in the order given.
4. For each entry of `assignments`, `PUT /devices/{device_uid}/settings/{channel_name}/profile` with
   its `profile_uid`. A non-null `replaces_profile_name` means the channel carries a profile of the
   user's: ask before you replace it.

What already exists is reused and left out of the proposal, so generating again adds no duplicates.

The generated numbers are generic. Fit them to the interview right after saving, with
`PUT /profiles`, within Design: a bedroom machine gets a lower idle than the preset gives, a card
that dumps its heat inside the case gets case fans that react sooner to the GPU temp.

Done when: every part of the proposal is saved, every assignment is applied, and for every interview
answer you have either changed a number or decided it needs none.

## Step 6: Modes

A Mode is a saved set of channel settings the user switches to with one click. `POST /modes` with a
name saves what is applied now.

1. Run Step 5 with the `Silent` preset, then save a Mode named `Silent`.
2. Run Step 5 with the `Performance` preset, then save a Mode named `Performance`.
3. Activate the one that fits what the user asked for.

Profile names carry the preset, so both sets live side by side.

Done when: the `Silent` and `Performance` Modes exist and one of them is active.

## Step 7: Measure

A run is one pass of this loop: apply the settings, wait for idle, start the load, wait for steady
temps, record, stop the load, cool down.

Steady means every temp moves less than 1 C over a minute. A liquid loop takes ten minutes or more:
judge it by the liquid temp, not the CPU temp.

Load:

- `POST /stress-test/cpu` and `POST /stress-test/gpu` start a load with a `duration_secs` of at
  most 600. `GET /stress-test/gpus` lists the GPUs. `GET /stress-test` shows what is running and
  `DELETE /stress-test` stops everything.
- A gaming machine gets CPU and GPU load together: the graphics card's heat is what the case fans
  have to remove.

Use the same load for every run:

- A stress program the user named in Step 2 comes first.
- CPU: `stress-ng` where it is installed. `GET /stress-test` reports `stress_ng_available`, and the
  CPU test takes `"backend": "stress_ng"`. You can also run the `stress-ng` CLI yourself for options
  the API does not offer. Without it, use the built-in CPU test.
- GPU: the built-in GPU test. Many installed `stress-ng` builds have no GPU support.
- Check the first run: `watts` should sit near what the part draws at full load, and the temps
  should climb. A load that leaves the part cool or drawing little power is the wrong load for this
  machine.
- A load you started yourself is yours to stop: `DELETE /stress-test` ends only the daemon's tests.

The user chose a level in Step 2. More testing time means fewer changes for them to make later:

- `basic`, about 2 minutes: one short run of the active Mode. It shows that the fans respond and
  that no limit trips. Nothing reaches steady, so the figures are a first impression.
- `medium`, about 10 minutes: one run of the active Mode, long enough for an air cooler to reach
  steady and for a liquid loop to come close.
- `thorough`, about an hour: the reference run and every Mode, each to steady, compared by the rules
  below. This is the level that finds the best setup.

Record for each run, polling `GET /status` every few seconds: idle temps and RPM, steady temps and
RPM under load, and CPU and GPU `watts` where reported. A steady figure is the average over the last
minute. `POST /status` with a `since` timestamp returns a run's history.

A `thorough` test runs in this order:

1. The reference run: every controllable fan and pump at 100%. It is a near-peak baseline. A setup
   can beat it, because with internal fans, or fans of mixed sizes or in odd positions, everything
   at 100% can upset the case pressure and starve the CPU cooler of air. When one does, repeat it to
   confirm, keep it, and run Step 8.
2. `Before agent setup`, only when the user had their own profiles, so the report can say what
   changed.
3. Each Mode you created.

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
After applying each Mode, ask them to listen at idle and again under load, from where they sit:

- `Silent`: can they hear it at idle?
- `Performance`: is the noise under load acceptable for the work they do?
- What kind of noise is it: an even rush of air, or a hum, rattle or whine at one speed?
- Do the fans audibly change speed?

The user's verdict by ear decides, even against a better temp. Step 9 turns each answer into a
change.

Done when: every run of the chosen level has recorded figures, and every Mode you ran has the user's
verdict by ear.

## Step 8: Case pressure

Optional: run it when the user wants the best result, or when a setup beat the reference run.
Positive pressure keeps dust out. Negative sometimes cools better, most often with a restrictive
front panel or a graphics card that dumps its heat inside the case, and pulls unfiltered air in
through every gap. Tell the user that trade.

1. Run Step 5 with `case_pressure` set to `Positive`, and save a Mode.
2. Run Step 5 with `Negative`, and save a second Mode. The two share one base profile.
3. Measure both with the same load, A, B, A.

Keep negative only when it wins by more than about 2 C at steady state. Otherwise keep positive.

Done when: both are measured, one is kept, and the user knows why.

## Step 9: Tune

Change a generated profile with `PUT /profiles`, within Design, when a measurement or the user's ear
calls for it:

- Fine temps, too loud at idle: lower the low end of the curve, down to `min_duty` at most.
- Fans audibly change speed: raise the delay or deviance of the profile's function, or the window of
  its smoothing sensor. Keep the curve.
- A hum, rattle or whine at one speed: move the curve point off that RPM. Keep the rest.
- Running well above the reference run with fans far from 100%: the curve is too low. Raise it.
- Liquid too warm: raise the radiator fans. They are what cools the liquid.
- CPU at its limit while the liquid stays cool: the heat is not leaving the die. Raise the pump, and
  when it is already at 100% suspect the cooler's mount or the pump itself.
- Too hot at steady state with fans at 100%: the limit is the hardware or the fan layout. A fan
  placed where it takes air from the CPU cooler, or a case with every fan blowing the same way, is
  fixed by moving a fan. Tell the user.

After each change, repeat Step 7 for that Mode at the chosen level.

Done when: every Mode you changed has figures and a verdict by ear taken after its last change.

## Step 10: Alerts

An Alert notifies the user when a reading leaves its range. Create one, with `POST /alerts`, only
for a limit that is certain for this machine. The Alert is active while the value is below `min` or
above `max`.

- A fan or pump that must never stop: one Alert on `RPM` with a `min` of 1, for every `AioPump`,
  `AioRadiator` and `CpuCooler` channel whose profile stays above 0% in every Mode you created.
- The CPU temp: an Alert on `Temp` with a `max` of 100.
- A temp whose driver reports its own critical limit:
  `GET /devices/{device_uid}/channels/{channel_name}/attributes` lists it as `TEMP_CRIT`. Use that
  value as the `max`.

Every other temp is left without an Alert. A graphics card's critical temp differs from card to
card, so it gets one only from its own `TEMP_CRIT`.

Set a `warmup_duration` of at least ten seconds, so a momentary spike or a fan starting up stays
quiet. `shutdown_on_activation` stays off unless the user asks for it. The user's existing Alerts
stay as they are.

Done when: every channel and temp named above has an Alert or a reason it got none, and the user has
heard which Alerts exist.

## Step 11: Dashboard

Give the user one Dashboard that shows only what this setup uses: every temp a profile follows and
every fan and pump with a role.

`POST /dashboards` with:

- `name`: `Cooling`. Saving a name that exists replaces that Dashboard, so a second run adds no
  copy.
- `channels`: one `device_uid` and `channel_name` per temp, fan and pump.
- `data_types`: `Temp`, `Duty` and `RPM`.
- `home`: true on a first setup, which makes it the Dashboard on the Home page. Where the user
  already had Dashboards of their own, ask first.

Done when: the request returned a `uid`.

## Step 12: Hand over

Ask the user to open the CoolerControl UI again and look over your work: the Modes, the profiles,
the Alerts and the `Cooling` Dashboard.

The report:

- the role and position of each channel, and the headers that read as empty
- the Modes you created and which is active
- the testing level, the figures of each run, and which Modes were left untested
- the user's verdict by ear for each Mode you ran
- everything you created, from your log
- each change you made to a generated profile, and why
- how to go back: activate `Before agent setup`

End the report by telling the user that agent-driven setup is in beta, and, in these terms: you can
make mistakes, this setup is a starting point, and it is on them to watch their temps and fans over
the next days and confirm the machine cools properly in real use. Offer to adjust anything they
find.

Done when: the user has opened the UI and has the report with every item above, the closing
statement included.

## Design

The generated setup carries the daemon's cooling design. Each profile has a shape and a temp it
follows. Keep both: change only its numbers, and only on a measurement or the user's ear.

- `CpuCooler` follows the CPU temp. CPU temps spike within a second, and a fan that chases them is
  loud: `Silent` follows a smoothed temp, the other presets go up at once and come down slowly. The
  curve stays at or above the fan's minimum duty.
- `GpuFan` follows the GPU temp. `Silent` and `Balanced` hold a flat 0% up to a knee, which keeps
  the card's own fan-stop at idle. Keep that flat run.
- `AioRadiator` follows the liquid: liquid minus ambient when both exist, then the liquid temp, then
  the CPU temp as a last resort. Liquid moves slowly, so the fans stay steady with no smoothing.
  With a GPU temp, the radiator fans also answer a hot card, whichever asks for more.
- `AioPump` holds flat speeds and jumps between them (see Pumps).
- `CaseIntake` and `CaseExhaust` share one demand: the higher of what the CPU and the GPU ask for.
  One role runs a fixed step below the other, which sets the case pressure, and holds 1% where the
  step would stop it.
- `LaptopFan` follows a smoothed CPU temp with high knees, and idles off in the quieter presets.

For every fan:

- A steady speed is quieter to the ear than a changing one. Prefer fewer, slower changes.
- Fans on one header share one speed. Tell the user when they want them apart.

## Limits

Stop the load, with `DELETE /stress-test` or by ending the tool you started, and activate
`Before agent setup` when:

- A liquid temp passes 50 C. Liquid is the one temp with a fixed ceiling: pump and tubing limits sit
  only a little above it.
- A controlled fan or pump reports 0 RPM under load.
- `GET /devices/health` reports a channel in failsafe.

CPU and GPU temps have no fixed number. Many CPUs hold their maximum temp for as long as a full load
lasts, around 95 C to 100 C and a little over for moments, even with every fan at 100%. That is the
chip working as designed. A GPU hotspot sensor reads far above the same card's edge sensor, past 100
C on some cards.

- What is normal for this machine comes from the reference run.
- `GET /devices/{device_uid}/channels/{channel_name}/attributes` gives a temp's own limits where the
  driver reports them.
- For any other doubt about a part, ask the user or look up its rated maximum.

## Pumps

The pump moves heat from the CPU die into the liquid, and the radiator fans move it from the liquid
into the air. A modern CPU packs so much heat into so small a die that it runs to its limit while
the liquid is still cool, most of all on low and mid grade pumps. High flow is what pulls that heat
off the die, so the daemon recommends the highest pump speed the user accepts. This is a safe,
maximum-cooling recommendation and the user may choose otherwise: manufacturers often suggest lower
fixed speeds, weighing noise and pump life as well. Measure when the user wants to know what a lower
speed costs on their machine.

- A pump runs whenever the machine is on.
- `Performance` and `Balanced`: the pump is a fixed 100%, audible or not. Lower it only when the
  user complains it is too loud, and warn them first that it can cost CPU cooling under load.
- `Silent`: the pump idles at the highest speed the user finds quiet, jumps to 100% under high load,
  and jumps back when the temp has clearly dropped. The generated profile does this with flat speeds
  (50%, 70%, 100%). Fit the lower speeds by ear: step the pump up, ask at each step, and keep the
  highest the user accepts. Where a pump becomes audible varies widely: some are silent only below
  30%, others up to 80%. The top stays at 100%.
- The `Silent` pump follows the CPU temp. That is pre-emptive: the pump speeds up as soon as the die
  runs hot, before the liquid has warmed.
- A pump changes speed rarely. Frequent changes are hard on a closed loop, and on some pumps a speed
  change is a slow firmware write that can collide with other commands. A pump profile is flat
  between jumps, with few speeds and a function that waits before it falls back.

## Laptops

Every fan takes the `LaptopFan` role. Skip Step 8. Fans that show as read-only are controlled by
firmware: tell the user, and leave them to it.
