use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

use eframe::egui;
use egui_plot::{Legend, Line, Plot, PlotPoints};
use smartimu::{
    BinaryDecoder, DeviceEvent, DeviceMessage, DeviceResponse, ImuId, ImuNodeInfo, Quaternion,
    RawSampleEvent, ResponseResult, WireMessage, decode_json,
};

const HISTORY_LEN: usize = 360;

fn main() -> eframe::Result<()> {
    eframe::run_native(
        "imu-euler-drift-viewer",
        eframe::NativeOptions::default(),
        Box::new(|_cc| Ok(Box::<EulerDriftApp>::default())),
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InputMode {
    Auto,
    Json,
    Binary,
}

impl InputMode {
    fn label(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Json => "json",
            Self::Binary => "binary",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AxisSelection {
    All,
    Roll,
    Pitch,
    Yaw,
}

impl AxisSelection {
    fn enabled(self, axis: usize) -> bool {
        matches!(self, Self::All)
            || matches!((self, axis), (Self::Roll, 0) | (Self::Pitch, 1) | (Self::Yaw, 2))
    }
}

enum ViewerEvent {
    Message(DeviceMessage),
    Status(String),
    RawLine(String),
}

#[derive(Clone, Copy, Debug, Default)]
struct EulerState {
    roll: f32,
    pitch: f32,
    yaw: f32,
    last_timestamp_us: Option<u64>,
}

#[derive(Default)]
struct ImuTrace {
    info: Option<ImuNodeInfo>,
    raw_euler: EulerState,
    processed_euler: Option<EulerState>,
    raw_baseline: Option<EulerState>,
    processed_baseline: Option<EulerState>,
    raw_history: VecDeque<[f64; 4]>,
    processed_history: VecDeque<[f64; 4]>,
    latest_raw_sample: Option<u32>,
    latest_processed_sample: Option<u32>,
}

struct EulerDriftApp {
    ports: Vec<String>,
    selected_port: usize,
    baud_rate: u32,
    input_mode: InputMode,
    axis_selection: AxisSelection,
    receiver: Option<Receiver<ViewerEvent>>,
    status: String,
    imus: HashMap<ImuId, ImuTrace>,
    log: VecDeque<String>,
    baseline_set: bool,
}

impl Default for EulerDriftApp {
    fn default() -> Self {
        Self {
            ports: available_ports(),
            selected_port: 0,
            baud_rate: 115_200,
            input_mode: InputMode::Auto,
            axis_selection: AxisSelection::All,
            receiver: None,
            status: String::from("disconnected"),
            imus: HashMap::new(),
            log: VecDeque::new(),
            baseline_set: false,
        }
    }
}

impl eframe::App for EulerDriftApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_events();

        egui::TopBottomPanel::top("toolbar").show(ctx, |ui| {
            ui.horizontal_wrapped(|ui| {
                if ui.button("refresh ports").clicked() {
                    self.ports = available_ports();
                    self.selected_port = self.selected_port.min(self.ports.len().saturating_sub(1));
                }

                let selected = self
                    .ports
                    .get(self.selected_port)
                    .cloned()
                    .unwrap_or_else(|| String::from("no ports"));
                egui::ComboBox::from_label("port")
                    .selected_text(selected)
                    .show_ui(ui, |ui| {
                        for (index, port) in self.ports.iter().enumerate() {
                            ui.selectable_value(&mut self.selected_port, index, port);
                        }
                    });

                ui.add(
                    egui::DragValue::new(&mut self.baud_rate)
                        .range(1_200..=3_000_000)
                        .speed(100.0)
                        .prefix("baud "),
                );

                egui::ComboBox::from_label("mode")
                    .selected_text(self.input_mode.label())
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.input_mode, InputMode::Auto, "auto");
                        ui.selectable_value(&mut self.input_mode, InputMode::Json, "json");
                        ui.selectable_value(&mut self.input_mode, InputMode::Binary, "binary");
                    });

                if ui.button("connect").clicked() {
                    self.connect();
                }
                if ui.button("disconnect").clicked() {
                    self.disconnect();
                }
                if ui.button("set baseline").clicked() {
                    self.set_baseline();
                }
                if ui.button("clear baseline").clicked() {
                    self.clear_baseline();
                }
                if ui.button("clear").clicked() {
                    self.imus.clear();
                    self.log.clear();
                    self.baseline_set = false;
                }

                ui.separator();
                ui.selectable_value(&mut self.axis_selection, AxisSelection::All, "all");
                ui.selectable_value(&mut self.axis_selection, AxisSelection::Roll, "r");
                ui.selectable_value(&mut self.axis_selection, AxisSelection::Pitch, "p");
                ui.selectable_value(&mut self.axis_selection, AxisSelection::Yaw, "y");
                ui.separator();
                ui.label(format!("status: {}", self.status));
            });
        });

        egui::SidePanel::right("status")
            .resizable(true)
            .default_width(250.0)
            .show(ctx, |ui| {
                ui.heading("Status");
                ui.label(format!("imus: {}", self.imus.len()));
                ui.label(format!("baseline: {}", self.baseline_set));
                ui.separator();
                for line in self.log.iter().rev().take(12) {
                    ui.monospace(line);
                }
            });

        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.heading("Euler Drift Comparison");
                    let mut ids: Vec<_> = self.imus.keys().copied().collect();
                    ids.sort_by_key(|id| (id.system_id, id.sensor_id));

                    for imu_id in ids {
                        let Some(trace) = self.imus.get(&imu_id) else {
                            continue;
                        };
                        ui.separator();
                        let label = trace
                            .info
                            .as_ref()
                            .and_then(|info| info.label.clone())
                            .unwrap_or_else(|| format!("imu-{}", imu_id.sensor_id));
                        ui.heading(format!("{}  {}/{}", label, imu_id.system_id, imu_id.sensor_id));
                        ui.horizontal(|ui| {
                            ui.label(format!(
                                "raw sample: {}",
                                trace
                                    .latest_raw_sample
                                    .map(|value| value.to_string())
                                    .unwrap_or_else(|| String::from("none"))
                            ));
                            ui.label(format!(
                                "processed sample: {}",
                                trace
                                    .latest_processed_sample
                                    .map(|value| value.to_string())
                                    .unwrap_or_else(|| String::from("none"))
                            ));
                        });

                        ui.columns(2, |columns| {
                            columns[0].label("Raw Euler drift [deg]");
                            draw_euler_plot(
                                &mut columns[0],
                                format!("raw-{}-{}", imu_id.system_id, imu_id.sensor_id),
                                &trace.raw_history,
                                self.axis_selection,
                            );
                            columns[1].label("Processed Euler drift [deg]");
                            draw_euler_plot(
                                &mut columns[1],
                                format!("processed-{}-{}", imu_id.system_id, imu_id.sensor_id),
                                &trace.processed_history,
                                self.axis_selection,
                            );
                        });
                    }
                });
        });

        ctx.request_repaint_after(Duration::from_millis(16));
    }
}

impl EulerDriftApp {
    fn connect(&mut self) {
        self.disconnect();
        let Some(port_name) = self.ports.get(self.selected_port).cloned() else {
            self.status = String::from("no serial ports");
            return;
        };
        self.status = format!("connecting {}", port_name);
        self.receiver = Some(spawn_serial_reader(port_name, self.baud_rate, self.input_mode));
    }

    fn disconnect(&mut self) {
        self.receiver = None;
        self.status = String::from("disconnected");
    }

    fn poll_events(&mut self) {
        let mut events = Vec::new();
        if let Some(receiver) = &self.receiver {
            while let Ok(event) = receiver.try_recv() {
                events.push(event);
                if events.len() > 512 {
                    break;
                }
            }
        }

        for event in events {
            match event {
                ViewerEvent::Message(message) => self.handle_message(message),
                ViewerEvent::Status(status) => self.status = status,
                ViewerEvent::RawLine(line) => self.push_log(line),
            }
        }
    }

    fn handle_message(&mut self, message: DeviceMessage) {
        match message {
            DeviceMessage::Response(DeviceResponse::Inventory(frame)) => {
                if let ResponseResult::Ok(payload) = frame.result {
                    for info in payload.imus {
                        let id = info.id;
                        self.imus.entry(id).or_default().info = Some(info);
                    }
                }
            }
            DeviceMessage::Response(_) => {}
            DeviceMessage::Event(DeviceEvent::RawSample(sample)) => {
                let trace = self.imus.entry(sample.payload.imu_id).or_default();
                update_raw_euler(&mut trace.raw_euler, &sample);
                trace.latest_raw_sample = Some(sample.payload.sample_index);
                if let Some(baseline) = trace.raw_baseline {
                    push_drift(
                        &mut trace.raw_history,
                        sample.payload.timestamp_us,
                        baseline,
                        trace.raw_euler,
                    );
                }
            }
            DeviceMessage::Event(DeviceEvent::Orientation(orientation)) => {
                let trace = self.imus.entry(orientation.payload.imu_id).or_default();
                let euler = quaternion_to_euler(orientation.payload.quaternion);
                trace.processed_euler = Some(euler);
                trace.latest_processed_sample = Some(orientation.payload.sample_index);
                if let Some(baseline) = trace.processed_baseline {
                    push_drift(
                        &mut trace.processed_history,
                        orientation.payload.timestamp_us,
                        baseline,
                        euler,
                    );
                }
            }
            DeviceMessage::Event(DeviceEvent::Error(error)) => {
                self.push_log(format!(
                    "device error {:?}: {}",
                    error.payload.error, error.payload.message
                ));
            }
            DeviceMessage::Event(DeviceEvent::Heartbeat(_)) | DeviceMessage::Event(DeviceEvent::ProbeDetected(_)) => {}
        }
    }

    fn set_baseline(&mut self) {
        for trace in self.imus.values_mut() {
            trace.raw_baseline = Some(trace.raw_euler);
            trace.processed_baseline = trace.processed_euler;
            trace.raw_history.clear();
            trace.processed_history.clear();
        }
        self.baseline_set = true;
        self.push_log(String::from("baseline captured"));
    }

    fn clear_baseline(&mut self) {
        for trace in self.imus.values_mut() {
            trace.raw_baseline = None;
            trace.processed_baseline = None;
            trace.raw_history.clear();
            trace.processed_history.clear();
        }
        self.baseline_set = false;
        self.push_log(String::from("baseline cleared"));
    }

    fn push_log(&mut self, line: String) {
        self.log.push_back(line.chars().take(180).collect());
        while self.log.len() > 64 {
            let _ = self.log.pop_front();
        }
    }
}

fn draw_euler_plot(
    ui: &mut egui::Ui,
    id: String,
    history: &VecDeque<[f64; 4]>,
    axis_selection: AxisSelection,
) {
    Plot::new(id)
        .legend(Legend::default())
        .height(210.0)
        .show(ui, |plot_ui| {
            let lines = [
                ("roll", 1, egui::Color32::from_rgb(230, 80, 80)),
                ("pitch", 2, egui::Color32::from_rgb(80, 190, 100)),
                ("yaw", 3, egui::Color32::from_rgb(90, 150, 240)),
            ];
            for (axis, (name, index, color)) in lines.iter().enumerate() {
                if axis_selection.enabled(axis) {
                    let points =
                        PlotPoints::from_iter(history.iter().map(|point| [point[0], point[*index]]));
                    plot_ui.line(Line::new(*name, points).color(*color));
                }
            }
        });
}

fn push_drift(
    history: &mut VecDeque<[f64; 4]>,
    timestamp_us: u64,
    baseline: EulerState,
    current: EulerState,
) {
    history.push_back([
        timestamp_us as f64 / 1_000_000.0,
        angle_delta_deg(current.roll, baseline.roll) as f64,
        angle_delta_deg(current.pitch, baseline.pitch) as f64,
        angle_delta_deg(current.yaw, baseline.yaw) as f64,
    ]);
    while history.len() > HISTORY_LEN {
        let _ = history.pop_front();
    }
}

fn angle_delta_deg(current: f32, baseline: f32) -> f32 {
    let mut delta = (current - baseline).to_degrees();
    while delta > 180.0 {
        delta -= 360.0;
    }
    while delta < -180.0 {
        delta += 360.0;
    }
    delta
}

fn update_raw_euler(state: &mut EulerState, sample: &RawSampleEvent) {
    let dt = if let Some(last) = state.last_timestamp_us {
        ((sample.payload.timestamp_us.saturating_sub(last)) as f32 / 1_000_000.0).clamp(0.0, 0.1)
    } else {
        0.0
    };
    state.last_timestamp_us = Some(sample.payload.timestamp_us);

    let gx = sample.payload.sample.imu6.gyro[0] as f32 * (1.0 / 16.0);
    let gy = sample.payload.sample.imu6.gyro[1] as f32 * (1.0 / 16.0);
    let gz = sample.payload.sample.imu6.gyro[2] as f32 * (1.0 / 16.0);
    state.roll += gx.to_radians() * dt;
    state.pitch += gy.to_radians() * dt;
    state.yaw += gz.to_radians() * dt;

    let ax = sample.payload.sample.imu6.accel[0] as f32;
    let ay = sample.payload.sample.imu6.accel[1] as f32;
    let az = sample.payload.sample.imu6.accel[2] as f32;
    let norm = (ax * ax + ay * ay + az * az).sqrt().max(1.0);
    let axn = ax / norm;
    let ayn = ay / norm;
    let azn = az / norm;
    let accel_roll = ayn.atan2(azn);
    let accel_pitch = (-axn).atan2((ayn * ayn + azn * azn).sqrt());
    let alpha = 0.98;
    state.roll = alpha * state.roll + (1.0 - alpha) * accel_roll;
    state.pitch = alpha * state.pitch + (1.0 - alpha) * accel_pitch;
}

fn quaternion_to_euler(q: Quaternion) -> EulerState {
    let sinr_cosp = 2.0 * (q.w * q.x + q.y * q.z);
    let cosr_cosp = 1.0 - 2.0 * (q.x * q.x + q.y * q.y);
    let roll = sinr_cosp.atan2(cosr_cosp);

    let sinp = 2.0 * (q.w * q.y - q.z * q.x);
    let pitch = if sinp.abs() >= 1.0 {
        sinp.signum() * core::f32::consts::FRAC_PI_2
    } else {
        sinp.asin()
    };

    let siny_cosp = 2.0 * (q.w * q.z + q.x * q.y);
    let cosy_cosp = 1.0 - 2.0 * (q.y * q.y + q.z * q.z);
    let yaw = siny_cosp.atan2(cosy_cosp);

    EulerState {
        roll,
        pitch,
        yaw,
        last_timestamp_us: None,
    }
}

fn available_ports() -> Vec<String> {
    serialport::available_ports()
        .map(|ports| ports.into_iter().map(|port| port.port_name).collect())
        .unwrap_or_default()
}

fn spawn_serial_reader(
    port_name: String,
    baud_rate: u32,
    input_mode: InputMode,
) -> Receiver<ViewerEvent> {
    let (tx, rx) = mpsc::channel();

    #[cfg(windows)]
    if input_mode == InputMode::Json {
        if let Ok(child) = spawn_powershell_json_reader(&port_name, baud_rate, tx.clone()) {
            thread::spawn(move || {
                let _child = child;
                loop {
                    thread::sleep(Duration::from_secs(3600));
                }
            });
            return rx;
        }
    }

    thread::spawn(move || {
        let open_name = normalize_serial_port_name(&port_name);
        let Ok(mut port) = serialport::new(open_name, baud_rate)
            .timeout(Duration::from_millis(200))
            .open()
        else {
            let _ = tx.send(ViewerEvent::Status(format!("failed to open {}", port_name)));
            return;
        };
        let _ = tx.send(ViewerEvent::Status(format!("opened {}", port_name)));

        let mut chunk = [0u8; 256];
        let mut line = Vec::<u8>::new();
        let mut packet = Vec::<u8>::new();
        let mut decoder = BinaryDecoder::new();
        let mut detected = input_mode;

        loop {
            match port.read(&mut chunk) {
                Ok(read) => {
                    for byte in &chunk[..read] {
                        match detected {
                            InputMode::Json => handle_json_byte(*byte, &mut line, &tx),
                            InputMode::Binary => handle_binary_byte(*byte, &mut packet, &mut decoder, &tx),
                            InputMode::Auto => {
                                if *byte == b'\n' {
                                    if let Some(message) = parse_json_line(&line) {
                                        detected = InputMode::Json;
                                        let _ = tx.send(ViewerEvent::Status(String::from("auto -> json")));
                                        let _ = tx.send(ViewerEvent::Message(message));
                                    } else if let Some(line) = raw_text_line(&line) {
                                        let _ = tx.send(ViewerEvent::RawLine(line));
                                    }
                                    line.clear();
                                } else if *byte == 0 {
                                    packet.push(0);
                                    if let Some(message) = parse_binary_packet(&mut decoder, &packet) {
                                        detected = InputMode::Binary;
                                        let _ = tx.send(ViewerEvent::Status(String::from("auto -> binary")));
                                        let _ = tx.send(ViewerEvent::Message(message));
                                    }
                                    packet.clear();
                                } else {
                                    push_bounded(&mut line, *byte, 4096);
                                    push_bounded(&mut packet, *byte, 4096);
                                }
                            }
                        }
                    }
                }
                Err(error) => {
                    let _ = tx.send(ViewerEvent::Status(format!("serial read error: {}", error)));
                    thread::sleep(Duration::from_millis(20));
                }
            }
        }
    });

    rx
}

fn handle_json_byte(byte: u8, line: &mut Vec<u8>, tx: &mpsc::Sender<ViewerEvent>) {
    if byte == b'\n' {
        if let Some(message) = parse_json_line(line) {
            let _ = tx.send(ViewerEvent::Message(message));
        } else if let Some(line) = raw_text_line(line) {
            let _ = tx.send(ViewerEvent::RawLine(line));
        }
        line.clear();
    } else {
        push_bounded(line, byte, 4096);
    }
}

fn handle_binary_byte(
    byte: u8,
    packet: &mut Vec<u8>,
    decoder: &mut BinaryDecoder,
    tx: &mpsc::Sender<ViewerEvent>,
) {
    if byte == 0 {
        packet.push(0);
        if let Some(message) = parse_binary_packet(decoder, packet) {
            let _ = tx.send(ViewerEvent::Message(message));
        }
        packet.clear();
    } else {
        push_bounded(packet, byte, 4096);
    }
}

#[cfg(windows)]
fn spawn_powershell_json_reader(
    port_name: &str,
    baud_rate: u32,
    tx: mpsc::Sender<ViewerEvent>,
) -> Result<std::process::Child, ()> {
    use std::process::{Command, Stdio};

    let script = format!(
        "$utf8 = New-Object System.Text.UTF8Encoding($false); \
         [Console]::OutputEncoding = $utf8; \
         $OutputEncoding = $utf8; \
         $port = New-Object System.IO.Ports.SerialPort '{port}',{baud},'None',8,'one'; \
         $port.ReadTimeout = 1000; \
         $port.Open(); \
         [Console]::WriteLine('__OPENED__'); \
         while ($true) {{ \
           try {{ [Console]::WriteLine($port.ReadLine()); }} \
           catch {{ Start-Sleep -Milliseconds 20 }} \
         }}",
        port = port_name,
        baud = baud_rate
    );

    let mut child = Command::new("powershell")
        .arg("-NoProfile")
        .arg("-NonInteractive")
        .arg("-WindowStyle")
        .arg("Hidden")
        .arg("-Command")
        .arg(script)
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|_| ())?;

    let stdout = child.stdout.take().ok_or(())?;
    let port_name = port_name.to_string();
    thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines().map_while(Result::ok) {
            let trimmed = line.trim();
            if trimmed == "__OPENED__" {
                let _ = tx.send(ViewerEvent::Status(format!("opened {} via powershell", port_name)));
            } else if let Some(message) = decode_json(trimmed).ok().and_then(wire_to_device_message) {
                let _ = tx.send(ViewerEvent::Message(message));
            } else if !trimmed.is_empty() {
                let _ = tx.send(ViewerEvent::RawLine(trimmed.chars().take(180).collect()));
            }
        }
    });

    Ok(child)
}

fn normalize_serial_port_name(port_name: &str) -> String {
    #[cfg(windows)]
    {
        let upper = port_name.to_ascii_uppercase();
        if upper.starts_with("COM") {
            let suffix = &port_name[3..];
            if suffix.parse::<u32>().map(|n| n >= 10).unwrap_or(false) {
                return format!(r"\\.\{}", port_name);
            }
        }
    }
    port_name.to_string()
}

fn parse_json_line(buffer: &[u8]) -> Option<DeviceMessage> {
    let line = std::str::from_utf8(buffer).ok()?.trim();
    if line.is_empty() {
        return None;
    }
    let json_start = line.find('{')?;
    decode_json(line[json_start..].trim())
        .ok()
        .and_then(wire_to_device_message)
}

fn parse_binary_packet(decoder: &mut BinaryDecoder, buffer: &[u8]) -> Option<DeviceMessage> {
    decoder
        .decode_packet(buffer)
        .ok()
        .and_then(wire_to_device_message)
}

fn wire_to_device_message(frame: WireMessage) -> Option<DeviceMessage> {
    match frame {
        WireMessage::Device(frame) => Some(frame),
        WireMessage::Host(_) => None,
    }
}

fn raw_text_line(buffer: &[u8]) -> Option<String> {
    let line = std::str::from_utf8(buffer).ok()?.trim();
    (!line.is_empty()).then(|| line.chars().take(180).collect())
}

fn push_bounded(buffer: &mut Vec<u8>, byte: u8, max: usize) {
    if buffer.len() >= max {
        buffer.clear();
    }
    buffer.push(byte);
}
