use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

use eframe::egui;
use smartimu::{
    BinaryDecoder, DeviceEvent, DeviceMessage, DeviceResponse, ImuId, ImuNodeInfo, Quaternion,
    RawSampleEvent, ResponseResult, WireMessage, decode_json,
};

fn main() -> eframe::Result<()> {
    eframe::run_native(
        "imu-compare-3d-viewer",
        eframe::NativeOptions::default(),
        Box::new(|_cc| Ok(Box::<Compare3dApp>::default())),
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

enum ViewerEvent {
    Message(DeviceMessage),
    Status(String),
    RawLine(String),
}

#[derive(Clone, Copy, Debug, Default)]
struct RawOrientation {
    roll: f32,
    pitch: f32,
    yaw: f32,
    last_timestamp_us: Option<u64>,
}

#[derive(Default)]
struct ImuState {
    info: Option<ImuNodeInfo>,
    raw_orientation: RawOrientation,
    processed_quaternion: Option<Quaternion>,
    raw_baseline: Option<Quaternion>,
    processed_baseline: Option<Quaternion>,
    latest_raw: Option<RawSampleEvent>,
    latest_processed_sample_index: Option<u32>,
}

struct Compare3dApp {
    ports: Vec<String>,
    selected_port: usize,
    baud_rate: u32,
    input_mode: InputMode,
    receiver: Option<Receiver<ViewerEvent>>,
    status: String,
    imus: HashMap<ImuId, ImuState>,
    active_imu_ids: Vec<ImuId>,
    log: VecDeque<String>,
}

impl Default for Compare3dApp {
    fn default() -> Self {
        Self {
            ports: available_ports(),
            selected_port: 0,
            baud_rate: 115_200,
            input_mode: InputMode::Auto,
            receiver: None,
            status: String::from("disconnected"),
            imus: HashMap::new(),
            active_imu_ids: Vec::new(),
            log: VecDeque::new(),
        }
    }
}

impl eframe::App for Compare3dApp {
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
                if ui.button("reset raw").clicked() {
                    for imu in self.imus.values_mut() {
                        imu.raw_orientation = RawOrientation::default();
                    }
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
                }

                ui.separator();
                ui.label(format!("status: {}", self.status));
                ui.label(format!("active: {}", self.active_imu_ids.len()));
            });
        });

        egui::SidePanel::right("status")
            .resizable(true)
            .default_width(260.0)
            .show(ctx, |ui| {
                ui.heading("Status");
                ui.label(format!("ports: {}", self.ports.len()));
                ui.label(format!("imus: {}", self.imus.len()));
                ui.separator();
                ui.heading("Recent");
                for line in self.log.iter().rev().take(12) {
                    ui.monospace(line);
                }
            });

        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.heading("3D Raw / Processed Comparison");
                    let mut ids: Vec<_> = self.imus.keys().copied().collect();
                    ids.sort_by_key(|id| (id.system_id, id.sensor_id));

                    for imu_id in ids {
                        let Some(imu) = self.imus.get(&imu_id) else {
                            continue;
                        };
                        ui.separator();
                        let label = imu
                            .info
                            .as_ref()
                            .and_then(|info| info.label.clone())
                            .unwrap_or_else(|| format!("imu-{}", imu_id.sensor_id));
                        ui.heading(format!("{}  {}/{}", label, imu_id.system_id, imu_id.sensor_id));
                        ui.horizontal(|ui| {
                            ui.label(format!(
                                "raw sample: {}",
                                imu.latest_raw
                                    .as_ref()
                                    .map(|raw| raw.payload.sample_index.to_string())
                                    .unwrap_or_else(|| String::from("none"))
                            ));
                            ui.label(format!(
                                "processed sample: {}",
                                imu.latest_processed_sample_index
                                    .map(|index| index.to_string())
                                    .unwrap_or_else(|| String::from("none"))
                            ));
                        });
                        ui.horizontal(|ui| {
                            ui.label(format!(
                                "raw drift: {}",
                                format_error_deg(
                                    imu.raw_baseline
                                        .map(|baseline| quaternion_angle_deg(
                                            baseline,
                                            raw_orientation_to_quaternion(imu.raw_orientation),
                                        ))
                                )
                            ));
                            ui.label(format!(
                                "processed drift: {}",
                                format_error_deg(imu.processed_baseline.and_then(|baseline| {
                                    imu.processed_quaternion
                                        .map(|current| quaternion_angle_deg(baseline, current))
                                }))
                            ));
                            ui.label(format!(
                                "improvement: {}",
                                format_error_deg(drift_improvement_deg(imu))
                            ));
                        });
                        ui.columns(2, |columns| {
                            columns[0].label("Raw 6-axis estimated attitude");
                            draw_orientation_box(&mut columns[0], OrientationDraw::Euler(imu.raw_orientation));
                            columns[1].label("Processed fusion quaternion");
                            draw_orientation_box(
                                &mut columns[1],
                                imu.processed_quaternion
                                    .map(OrientationDraw::Quaternion)
                                    .unwrap_or(OrientationDraw::Euler(RawOrientation::default())),
                            );
                        });
                    }
                });
        });

        ctx.request_repaint_after(Duration::from_millis(16));
    }
}

impl Compare3dApp {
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
                let imu = self.imus.entry(sample.payload.imu_id).or_default();
                update_raw_orientation(&mut imu.raw_orientation, &sample);
                imu.latest_raw = Some(sample);
            }
            DeviceMessage::Event(DeviceEvent::Orientation(orientation)) => {
                let imu = self.imus.entry(orientation.payload.imu_id).or_default();
                imu.processed_quaternion = Some(orientation.payload.quaternion);
                imu.latest_processed_sample_index = Some(orientation.payload.sample_index);
            }
            DeviceMessage::Event(DeviceEvent::Heartbeat(heartbeat)) => {
                self.active_imu_ids = heartbeat.payload.active_imu_ids;
            }
            DeviceMessage::Event(DeviceEvent::Error(error)) => {
                self.push_log(format!(
                    "device error {:?}: {}",
                    error.payload.error, error.payload.message
                ));
            }
            DeviceMessage::Event(DeviceEvent::ProbeDetected(_)) => {}
        }
    }

    fn push_log(&mut self, line: String) {
        self.log.push_back(line.chars().take(180).collect());
        while self.log.len() > 64 {
            let _ = self.log.pop_front();
        }
    }

    fn set_baseline(&mut self) {
        for imu in self.imus.values_mut() {
            imu.raw_baseline = Some(raw_orientation_to_quaternion(imu.raw_orientation));
            imu.processed_baseline = imu.processed_quaternion;
        }
        self.push_log(String::from("baseline captured"));
    }

    fn clear_baseline(&mut self) {
        for imu in self.imus.values_mut() {
            imu.raw_baseline = None;
            imu.processed_baseline = None;
        }
        self.push_log(String::from("baseline cleared"));
    }
}

fn update_raw_orientation(state: &mut RawOrientation, sample: &RawSampleEvent) {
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

#[derive(Clone, Copy)]
enum OrientationDraw {
    Euler(RawOrientation),
    Quaternion(Quaternion),
}

fn draw_orientation_box(ui: &mut egui::Ui, orientation: OrientationDraw) {
    let desired_size = egui::vec2(ui.available_width(), 260.0);
    let (rect, _) = ui.allocate_exact_size(desired_size, egui::Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_stroke(
        rect,
        4.0,
        egui::Stroke::new(1.0, egui::Color32::from_rgb(80, 90, 105)),
        egui::StrokeKind::Inside,
    );

    let state = match orientation {
        OrientationDraw::Euler(state) => state,
        OrientationDraw::Quaternion(q) => quaternion_to_raw_orientation(q),
    };
    let center = rect.center();
    let radius = rect.width().min(rect.height()) * 0.26;
    draw_wireframe_cube(&painter, center, radius, state);
    painter.text(
        rect.left_top() + egui::vec2(10.0, 10.0),
        egui::Align2::LEFT_TOP,
        format!(
            "r={:.1} p={:.1} y={:.1}",
            state.roll.to_degrees(),
            state.pitch.to_degrees(),
            state.yaw.to_degrees()
        ),
        egui::TextStyle::Body.resolve(ui.style()),
        ui.visuals().text_color(),
    );
}

fn quaternion_to_raw_orientation(q: Quaternion) -> RawOrientation {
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

    RawOrientation {
        roll,
        pitch,
        yaw,
        last_timestamp_us: None,
    }
}

fn raw_orientation_to_quaternion(orientation: RawOrientation) -> Quaternion {
    let (sr, cr) = (orientation.roll * 0.5).sin_cos();
    let (sp, cp) = (orientation.pitch * 0.5).sin_cos();
    let (sy, cy) = (orientation.yaw * 0.5).sin_cos();

    Quaternion {
        w: cr * cp * cy + sr * sp * sy,
        x: sr * cp * cy - cr * sp * sy,
        y: cr * sp * cy + sr * cp * sy,
        z: cr * cp * sy - sr * sp * cy,
    }
}

fn quaternion_angle_deg(a: Quaternion, b: Quaternion) -> f32 {
    let dot = a.w * b.w + a.x * b.x + a.y * b.y + a.z * b.z;
    let dot = dot.abs().clamp(-1.0, 1.0);
    2.0 * dot.acos().to_degrees()
}

fn drift_improvement_deg(imu: &ImuState) -> Option<f32> {
    let raw = imu
        .raw_baseline
        .map(|baseline| quaternion_angle_deg(baseline, raw_orientation_to_quaternion(imu.raw_orientation)))?;
    let processed = imu.processed_baseline.and_then(|baseline| {
        imu.processed_quaternion
            .map(|current| quaternion_angle_deg(baseline, current))
    })?;
    Some(raw - processed)
}

fn format_error_deg(value: Option<f32>) -> String {
    value
        .map(|value| format!("{:.2} deg", value))
        .unwrap_or_else(|| String::from("no baseline"))
}

fn draw_wireframe_cube(
    painter: &egui::Painter,
    center: egui::Pos2,
    radius: f32,
    orientation: RawOrientation,
) {
    let vertices = [
        [-1.0, -1.0, -1.0],
        [1.0, -1.0, -1.0],
        [1.0, 1.0, -1.0],
        [-1.0, 1.0, -1.0],
        [-1.0, -1.0, 1.0],
        [1.0, -1.0, 1.0],
        [1.0, 1.0, 1.0],
        [-1.0, 1.0, 1.0],
    ];
    let edges = [
        (0, 1),
        (1, 2),
        (2, 3),
        (3, 0),
        (4, 5),
        (5, 6),
        (6, 7),
        (7, 4),
        (0, 4),
        (1, 5),
        (2, 6),
        (3, 7),
    ];
    let projected: Vec<_> = vertices
        .iter()
        .map(|vertex| project_vertex(center, radius, *vertex, orientation))
        .collect();
    for (a, b) in edges {
        painter.line_segment(
            [projected[a], projected[b]],
            egui::Stroke::new(1.5, egui::Color32::from_rgb(120, 180, 255)),
        );
    }
    painter.line_segment(
        [
            center,
            project_vertex(center, radius * 1.2, [1.6, 0.0, 0.0], orientation),
        ],
        egui::Stroke::new(2.0, egui::Color32::RED),
    );
    painter.line_segment(
        [
            center,
            project_vertex(center, radius * 1.2, [0.0, 1.6, 0.0], orientation),
        ],
        egui::Stroke::new(2.0, egui::Color32::GREEN),
    );
    painter.line_segment(
        [
            center,
            project_vertex(center, radius * 1.2, [0.0, 0.0, 1.6], orientation),
        ],
        egui::Stroke::new(2.0, egui::Color32::BLUE),
    );
}

fn project_vertex(
    center: egui::Pos2,
    radius: f32,
    vertex: [f32; 3],
    orientation: RawOrientation,
) -> egui::Pos2 {
    let [mut x, mut y, mut z] = vertex;
    let (sr, cr) = orientation.roll.sin_cos();
    let (sp, cp) = orientation.pitch.sin_cos();
    let (sy, cy) = orientation.yaw.sin_cos();

    let y1 = y * cr - z * sr;
    let z1 = y * sr + z * cr;
    y = y1;
    z = z1;

    let x2 = x * cp + z * sp;
    let z2 = -x * sp + z * cp;
    x = x2;
    z = z2;

    let x3 = x * cy - y * sy;
    let y3 = x * sy + y * cy;
    x = x3;
    y = y3;

    let perspective = 1.0 / (1.0 + z * 0.35);
    egui::pos2(
        center.x + x * radius * perspective,
        center.y - y * radius * perspective,
    )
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
