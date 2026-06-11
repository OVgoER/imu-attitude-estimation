use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

use eframe::egui;
use egui_plot::{Legend, Line, Plot, PlotPoints};
use smartimu::{
    BinaryDecoder, DeviceEvent, DeviceMessage, DeviceResponse, ImuId, ImuNodeInfo,
    OrientationEvent, RawSampleEvent, ResponseResult, WireMessage, decode_json,
};

const HISTORY_LEN: usize = 300;

fn main() -> eframe::Result<()> {
    eframe::run_native(
        "imu-compare-viewer",
        eframe::NativeOptions::default(),
        Box::new(|_cc| Ok(Box::<CompareApp>::default())),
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
enum DataMode {
    SixAxis,
    Quaternion,
}

impl DataMode {
    fn label(self) -> &'static str {
        match self {
            Self::SixAxis => "six-axis",
            Self::Quaternion => "quaternion",
        }
    }
}

enum ViewerEvent {
    Message(DeviceMessage),
    Status(String),
    RawLine(String),
}

#[derive(Default)]
struct ImuTrace {
    info: Option<ImuNodeInfo>,
    raw_history: VecDeque<[f64; 7]>,
    physical_history: VecDeque<[f64; 7]>,
    quaternion_history: VecDeque<[f64; 5]>,
    processed_history: VecDeque<[f64; 5]>,
    latest_raw: Option<RawSampleEvent>,
    latest_orientation: Option<OrientationEvent>,
}

struct CompareApp {
    ports: Vec<String>,
    selected_port: usize,
    baud_rate: u32,
    input_mode: InputMode,
    data_mode: DataMode,
    receiver: Option<Receiver<ViewerEvent>>,
    status: String,
    traces: HashMap<ImuId, ImuTrace>,
    active_imu_ids: Vec<ImuId>,
    errors: VecDeque<String>,
    collapsed: HashMap<ImuId, bool>,
}

impl Default for CompareApp {
    fn default() -> Self {
        Self {
            ports: available_ports(),
            selected_port: 0,
            baud_rate: 115_200,
            input_mode: InputMode::Auto,
            data_mode: DataMode::SixAxis,
            receiver: None,
            status: String::from("disconnected"),
            traces: HashMap::new(),
            active_imu_ids: Vec::new(),
            errors: VecDeque::new(),
            collapsed: HashMap::new(),
        }
    }
}

impl eframe::App for CompareApp {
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

                egui::ComboBox::from_label("data")
                    .selected_text(self.data_mode.label())
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.data_mode, DataMode::SixAxis, "six-axis");
                        ui.selectable_value(&mut self.data_mode, DataMode::Quaternion, "quaternion");
                    });

                if ui.button("connect").clicked() {
                    self.connect();
                }
                if ui.button("disconnect").clicked() {
                    self.disconnect();
                }
                if ui.button("clear").clicked() {
                    self.traces.clear();
                    self.errors.clear();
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
                ui.label(format!("imus: {}", self.traces.len()));
                ui.separator();
                ui.heading("Recent Lines");
                if self.errors.is_empty() {
                    ui.label("none");
                } else {
                    for line in self.errors.iter().rev().take(12) {
                        ui.monospace(line);
                    }
                }
            });

        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.heading("Raw vs Processed");
                    let mut ids: Vec<_> = self.traces.keys().copied().collect();
                    ids.sort_by_key(|id| (id.system_id, id.sensor_id));

                    for imu_id in ids {
                        let Some(trace) = self.traces.get(&imu_id) else {
                            continue;
                        };
                        ui.separator();
                        let title = trace
                            .info
                            .as_ref()
                            .and_then(|info| info.label.clone())
                            .unwrap_or_else(|| format!("imu-{}", imu_id.sensor_id));
                        ui.horizontal(|ui| {
                            ui.heading(format!("{}  {}/{}", title, imu_id.system_id, imu_id.sensor_id));
                            let entry = self.collapsed.entry(imu_id).or_insert(false);
                            if ui.small_button(if *entry { "expand" } else { "collapse" }).clicked() {
                                *entry = !*entry;
                            }
                            if let Some(raw) = &trace.latest_raw {
                                ui.label(format!("raw sample {}", raw.payload.sample_index));
                            }
                            if let Some(orientation) = &trace.latest_orientation {
                                ui.label(format!("orientation sample {}", orientation.payload.sample_index));
                            }
                        });

                        if *self.collapsed.get(&imu_id).unwrap_or(&false) {
                            continue;
                        }

                        match self.data_mode {
                            DataMode::SixAxis => {
                                draw_raw_plot(ui, imu_id, &trace.raw_history);
                                draw_physical_plot(ui, imu_id, &trace.physical_history);
                            }
                            DataMode::Quaternion => {
                                draw_quaternion_plot(ui, imu_id, &trace.quaternion_history);
                                draw_processed_plot(ui, imu_id, &trace.processed_history);
                            }
                        }
                    }
                });
        });

        ctx.request_repaint_after(Duration::from_millis(16));
    }
}

impl CompareApp {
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
                ViewerEvent::RawLine(line) => self.push_error(line),
            }
        }
    }

    fn handle_message(&mut self, message: DeviceMessage) {
        match message {
            DeviceMessage::Response(DeviceResponse::Inventory(frame)) => {
                if let ResponseResult::Ok(payload) = frame.result {
                    for info in payload.imus {
                        let id = info.id;
                        self.traces.entry(id).or_default().info = Some(info);
                    }
                }
            }
            DeviceMessage::Response(_) => {}
            DeviceMessage::Event(DeviceEvent::RawSample(sample)) => {
                let trace = self.traces.entry(sample.payload.imu_id).or_default();
                let timestamp_s = sample.payload.timestamp_us as f64 / 1_000_000.0;
                trace.raw_history.push_back([
                    timestamp_s,
                    sample.payload.sample.imu6.accel[0] as f64,
                    sample.payload.sample.imu6.accel[1] as f64,
                    sample.payload.sample.imu6.accel[2] as f64,
                    sample.payload.sample.imu6.gyro[0] as f64,
                    sample.payload.sample.imu6.gyro[1] as f64,
                    sample.payload.sample.imu6.gyro[2] as f64,
                ]);
                trim_history(&mut trace.raw_history);
                if let Some(info) = &trace.info {
                    let scale = smartimu::Imu6Scale::from(info.sample_config);
                    let physical = sample.payload.sample.imu6.to_physical(scale);
                    trace.physical_history.push_back([
                        timestamp_s,
                        physical.accel_g[0] as f64,
                        physical.accel_g[1] as f64,
                        physical.accel_g[2] as f64,
                        physical.gyro_dps[0] as f64,
                        physical.gyro_dps[1] as f64,
                        physical.gyro_dps[2] as f64,
                    ]);
                    trim_history(&mut trace.physical_history);
                }
                trace.latest_raw = Some(sample);
            }
            DeviceMessage::Event(DeviceEvent::Orientation(orientation)) => {
                let trace = self.traces.entry(orientation.payload.imu_id).or_default();
                let timestamp_s = orientation.payload.timestamp_us as f64 / 1_000_000.0;
                let q = orientation.payload.quaternion;
                trace
                    .quaternion_history
                    .push_back([timestamp_s, q.w as f64, q.x as f64, q.y as f64, q.z as f64]);
                trim_history(&mut trace.quaternion_history);
                trace
                    .processed_history
                    .push_back([timestamp_s, q.w as f64, q.x as f64, q.y as f64, q.z as f64]);
                trim_history(&mut trace.processed_history);
                trace.latest_orientation = Some(orientation);
            }
            DeviceMessage::Event(DeviceEvent::Heartbeat(heartbeat)) => {
                self.active_imu_ids = heartbeat.payload.active_imu_ids;
            }
            DeviceMessage::Event(DeviceEvent::Error(error)) => {
                self.push_error(format!(
                    "device error {:?}: {}",
                    error.payload.error, error.payload.message
                ));
            }
            DeviceMessage::Event(DeviceEvent::ProbeDetected(_)) => {}
        }
    }

    fn push_error(&mut self, line: String) {
        self.errors.push_back(line.chars().take(180).collect());
        while self.errors.len() > 64 {
            let _ = self.errors.pop_front();
        }
    }
}

fn draw_raw_plot(ui: &mut egui::Ui, imu_id: ImuId, history: &VecDeque<[f64; 7]>) {
    ui.label("Raw data: accel(raw) + gyro(raw)");
    Plot::new(format!("raw-{}-{}", imu_id.system_id, imu_id.sensor_id))
        .legend(Legend::default())
        .height(180.0)
        .show(ui, |plot_ui| {
            let names = ["ax", "ay", "az", "gx", "gy", "gz"];
            for (index, name) in names.iter().enumerate() {
                let points = PlotPoints::from_iter(history.iter().map(|point| [point[0], point[index + 1]]));
                plot_ui.line(Line::new(*name, points));
            }
        });
}

fn draw_physical_plot(ui: &mut egui::Ui, imu_id: ImuId, history: &VecDeque<[f64; 7]>) {
    ui.label("Processed data: accel[g] + gyro[dps]");
    Plot::new(format!("physical-{}-{}", imu_id.system_id, imu_id.sensor_id))
        .legend(Legend::default())
        .height(180.0)
        .show(ui, |plot_ui| {
            let names = ["ax[g]", "ay[g]", "az[g]", "gx[dps]", "gy[dps]", "gz[dps]"];
            for (index, name) in names.iter().enumerate() {
                let points = PlotPoints::from_iter(history.iter().map(|point| [point[0], point[index + 1]]));
                plot_ui.line(Line::new(*name, points));
            }
        });
}

fn draw_quaternion_plot(ui: &mut egui::Ui, imu_id: ImuId, history: &VecDeque<[f64; 5]>) {
    ui.label("Raw data: quaternion w/x/y/z");
    Plot::new(format!("quaternion-{}-{}", imu_id.system_id, imu_id.sensor_id))
        .legend(Legend::default())
        .height(180.0)
        .show(ui, |plot_ui| {
            let names = ["qw", "qx", "qy", "qz"];
            for (index, name) in names.iter().enumerate() {
                let points = PlotPoints::from_iter(history.iter().map(|point| [point[0], point[index + 1]]));
                plot_ui.line(Line::new(*name, points));
            }
        });
}

fn draw_processed_plot(ui: &mut egui::Ui, imu_id: ImuId, history: &VecDeque<[f64; 5]>) {
    ui.label("Processed data: quaternion w/x/y/z");
    Plot::new(format!("processed-{}-{}", imu_id.system_id, imu_id.sensor_id))
        .legend(Legend::default())
        .height(180.0)
        .show(ui, |plot_ui| {
            let names = ["qw", "qx", "qy", "qz"];
            for (index, name) in names.iter().enumerate() {
                let points = PlotPoints::from_iter(history.iter().map(|point| [point[0], point[index + 1]]));
                plot_ui.line(Line::new(*name, points));
            }
        });
}

fn trim_history<const N: usize>(history: &mut VecDeque<[f64; N]>) {
    while history.len() > HISTORY_LEN {
        let _ = history.pop_front();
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
