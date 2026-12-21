//! Timeline range export. Do all decoding and encoding away from the UI thread.
use super::*;
use std::io::Write;
use std::process::{Command, Stdio};

fn encoder() -> Result<Command, String> {
    let mut cmd = Command::new(serpent_media::ffmpeg().map_err(|e| e.to_string())?);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-n"]);
    Ok(cmd)
}

fn h264(cmd: &mut Command) {
    cmd.args([
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-crf",
        "17",
        "-vf",
        "pad=ceil(iw/2)*2:ceil(ih/2)*2",
        "-pix_fmt",
        "yuv420p",
        "-movflags",
        "+faststart",
    ]);
}

fn save(
    source: &Path,
    start: f64,
    end: f64,
    ext: &str,
    write: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<PathBuf, String> {
    if !(start >= 0. && end > start && end.is_finite()) {
        return Err("请选择有效的截取范围".into());
    }
    let stem = source.file_stem().unwrap_or_default().to_string_lossy();
    let base = format!("{stem}_clip_{:.0}-{:.0}ms", start * 1000., end * 1000.);
    let parent = source.parent().ok_or("源文件目录不可用")?;
    let id = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let temp = parent.join(format!(".cubby-tmp-{}-{id}.{ext}", std::process::id()));
    let result = write(&temp).and_then(|_| {
        for i in 0..10000 {
            let suffix = if i == 0 {
                String::new()
            } else {
                format!("_{i}")
            };
            let dest = parent.join(format!("{base}{suffix}.{ext}"));
            if dest.exists() {
                continue;
            }
            // Windows rename replaces existing files. Reserve the destination first.
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&dest)
            {
                Ok(file) => drop(file),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.to_string()),
            }
            if let Err(e) = std::fs::rename(&temp, &dest) {
                let _ = std::fs::remove_file(&dest);
                return Err(e.to_string());
            }
            return Ok(dest);
        }
        Err("同名文件过多".into())
    });
    if result.is_err() {
        let _ = std::fs::remove_file(temp);
    }
    result
}

fn trim(source: &Path, start: f64, end: f64, video: bool) -> Result<PathBuf, String> {
    save(
        source,
        start,
        end,
        if video { "mp4" } else { "wav" },
        |out| {
            let mut cmd = encoder()?;
            cmd.arg("-ss")
                .arg(start.to_string())
                .arg("-i")
                .arg(source)
                .arg("-t")
                .arg((end - start).to_string());
            if video {
                cmd.args([
                    "-map", "0:v:0", "-map", "0:a:0?", "-c:a", "aac", "-b:a", "192k",
                ]);
                h264(&mut cmd);
            } else {
                cmd.args(["-map", "0:a:0", "-vn", "-c:a", "pcm_s24le"]);
            }
            let result = cmd.arg(out).output().map_err(|e| e.to_string())?;
            if !result.status.success() {
                return Err(String::from_utf8_lossy(&result.stderr)
                    .chars()
                    .take(220)
                    .collect());
            }
            Ok(())
        },
    )
}

fn frames(
    out: &Path,
    count: usize,
    fps: f64,
    audio: Option<(&Path, f64)>,
    mut read: impl FnMut(usize) -> Result<RgbaImage, String>,
) -> Result<(), String> {
    if count == 0 {
        return Err("所选范围没有可导出的帧".into());
    }
    let first = read(0)?;
    let dims = first.dimensions();
    let mut cmd = encoder()?;
    cmd.args(["-f", "rawvideo", "-pixel_format", "rgba", "-video_size"])
        .arg(format!("{}x{}", dims.0, dims.1))
        .arg("-framerate")
        .arg(fps.to_string())
        .args(["-i", "pipe:0"]);
    if let Some((path, start)) = audio {
        cmd.arg("-ss")
            .arg(start.to_string())
            .arg("-i")
            .arg(path)
            .args(["-map", "0:v", "-map", "1:a:0", "-c:a", "aac"])
            .arg("-t")
            .arg((count as f64 / fps).to_string());
    }
    h264(&mut cmd);
    let mut child = cmd
        .arg(out)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut input = child.stdin.take().unwrap();
    let mut err = child.stderr.take().unwrap();
    let errors = std::thread::spawn(move || {
        use std::io::Read;
        let mut bytes = Vec::new();
        let _ = err.read_to_end(&mut bytes);
        String::from_utf8_lossy(&bytes)
            .chars()
            .take(220)
            .collect::<String>()
    });
    let result = (|| -> Result<(), String> {
        input.write_all(first.as_raw()).map_err(|e| e.to_string())?;
        for index in 1..count {
            let pixels = read(index)?;
            if pixels.dimensions() != dims {
                return Err(format!("第 {} 帧分辨率不同", index + 1));
            }
            input
                .write_all(pixels.as_raw())
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    })();
    drop(input);
    let status = child.wait().map_err(|e| e.to_string())?;
    let reason = errors.join().unwrap_or_default();
    if !status.success() && !reason.is_empty() {
        return Err(reason);
    }
    result?;
    if !status.success() {
        return Err("视频编码失败".into());
    }
    Ok(())
}

#[cfg(test)]
#[core::prelude::v1::test]
fn range_wrap_and_export() {
    let mut v=Viewer::default();
    v.clip=Some(Clip {frames:vec![RgbaImage::new(16,16);8],
        ends:(1..=8).map(|i|Duration::from_millis(i*125)).collect(),
        description:String::new(),hdr:None});
    v.toggle_range(false);
    v.range_handle=Some(LoopHandle::Start);
    v.move_range(0.24);
    v.range_handle=Some(LoopHandle::End);
    v.move_range(0.76);
    assert_eq!(v.play_range,Some((0.25,0.75)));
    v.position=Duration::from_millis(625);
    v.advance(Duration::from_millis(125));
    assert_eq!(v.position,Duration::from_millis(250));
    v.toggle_range(true);
    assert_eq!(v.play_range,Some((0.25,0.75)));
    v.position=Duration::from_millis(625);
    v.advance(Duration::from_millis(125));
    assert_eq!(v.position,Duration::from_millis(750));
    v.toggle_range(true);
    assert!(v.play_range.is_none());
    v.toggle_range(true);
    assert!(v.cutting && v.play_range==Some((0.,1.)));
    if serpent_media::ffmpeg().is_err(){return}
    let dir=tempfile::tempdir().unwrap();
    let video=dir.path().join("序列.mp4");
    frames(&video,8,8.,None,|i|Ok(RgbaImage::from_pixel(32,32,image::Rgba([i as u8*30,80,130,255])))).unwrap();
    let cut=trim(&video,0.25,0.75,true).unwrap();
    let again=trim(&video,0.25,0.75,true).unwrap();
    assert_ne!(cut,again);
    let decoded=encoder().unwrap().arg("-i").arg(cut).args(["-f","rawvideo","-pix_fmt","rgba","pipe:1"]).output().unwrap();
    assert!(decoded.status.success());
    assert_eq!(decoded.stdout.len(),4*32*32*4);
    assert!(decoded.stdout[0].abs_diff(60)<6);
}

impl Viewer {
    pub(super) fn toggle_range(&mut self, cut: bool) {
        self.range_handle = None;
        let active = self.play_range.is_some() && self.cutting == cut;
        self.cutting = cut && !active;
        self.play_range = if active {None} else {Some(self.play_range.unwrap_or((0.,1.)))};
    }
    pub(super) fn move_range(&mut self, ratio: f64) {
        let Some((a, b)) = self.play_range else {
            return;
        };
        let duration = self.duration().max(1e-6);
        let mut at = ratio.clamp(0., 1.);
        let step = if let Some(player) = &self.player {
            (1. / player.effective_fps().max(1.) / duration).min(1.)
        } else if let Some(clip) = &self.clip {
            let i = clip
                .ends
                .partition_point(|t| t.as_secs_f64() < at * duration);
            let left = if i == 0 {
                0.
            } else {
                clip.ends[i - 1].as_secs_f64() / duration
            };
            let right = clip
                .ends
                .get(i)
                .map(|t| t.as_secs_f64() / duration)
                .unwrap_or(1.);
            at = if at - left < right - at { left } else { right };
            1e-8
        } else {
            return;
        };
        self.play_range = Some(match self.range_handle {
            Some(LoopHandle::Start) if at < b => (at.min(b - step).max(0.), b),
            Some(LoopHandle::End) if at > a => (a, at.max(a + step).min(1.)),
            _ => (a, b),
        });
    }
    pub(super) fn export_range(&mut self) {
        if self.frame_job.is_some() {
            return;
        }
        let Some(source) = self.path.clone() else {
            return;
        };
        let (tx, rx) = mpsc::channel();
        if let Some(model) = &self.model {
            let Some((a, b)) = model.loop_range else {
                return;
            };
            let (start, end) = (a as f64, b as f64);
            let mesh = model.mesh.clone();
            let (camera, mode, exposure, tuning, ground) = (
                model.camera,
                model.mode,
                model.exposure,
                model.tuning,
                model.ground,
            );
            let environment = if mode.shaded() && model.light_preset == 0 && !model.env_background {
                None
            } else {
                model.environment.clone()
            };
            let (background, bones, index) =
                (model.env_background, model.show_bones, model.clip_index);
            let audio = model.sync_audio.as_ref().map(|a| a.path.clone());
            let (w, h) = model.viewport_size;
            let (width, height) = if w == 0 || h == 0 {
                (1280, 720)
            } else {
                (w, h)
            };
            std::thread::spawn(move || {
                let result = save(&source, start, end, "mp4", |out| {
                    let rig = mesh.armature.clone().ok_or("缺少动画")?;
                    let fps = rig
                        .clips
                        .get(index)
                        .ok_or("动画不可用")?
                        .fps
                        .unwrap_or(24.)
                        .clamp(1., 120.) as f64;
                    let (mut view, _) = ModelView::from_mesh((*mesh).clone(), &source);
                    view.mesh = mesh;
                    view.clip_index = index;
                    frames(
                        out,
                        ((end - start) * fps - 0.00001).ceil().max(1.) as usize,
                        fps,
                        audio.as_deref().map(|p| (p, start)),
                        |i| {
                            view.clip_time = (start + i as f64 / fps) as f32;
                            view.update_pose();
                            let mesh = view.posed.as_ref().unwrap_or(&view.mesh);
                            let opts = serpent_model::RenderOptions {
                                width,
                                height,
                                camera,
                                mode,
                                environment: environment.as_deref(),
                                env_background: background,
                                background: [28, 30, 34],
                                ground,
                                exposure,
                                tuning,
                            };
                            let mut pixels = crate::model_gpu::render(mesh, &opts)
                                .unwrap_or_else(|| serpent_model::render(mesh, &opts));
                            if bones {
                                let local = rig.sample(index, view.clip_time);
                                draw_bone_overlay(&mut pixels, &rig.bone_segments(&local), &camera);
                                draw_joint_labels(
                                    &mut pixels,
                                    &rig.node_positions(&local),
                                    &camera,
                                    None,
                                );
                            }
                            Ok(pixels)
                        },
                    )
                });
                let _ = tx.send(result);
            });
        } else {
            let Some((a, b)) = self.play_range else {
                return;
            };
            let (start, end) = (a * self.duration(), b * self.duration());
            let video = self.player.as_ref().map(|p| p.has_video);
            let files = self.sequence_paths.clone();
            let fps = self.fps as f64;
            let ends = self
                .clip
                .as_ref()
                .map(|c| c.ends.clone())
                .unwrap_or_default();
            std::thread::spawn(move || {
                let result = if let Some(video) = video {
                    trim(&source, start, end, video)
                } else {
                    let from = ends.partition_point(|t| t.as_secs_f64() <= start + 1e-7);
                    let until = ends
                        .partition_point(|t| t.as_secs_f64() < end - 1e-7)
                        .saturating_add(1)
                        .min(ends.len());
                    if !files.is_empty() {
                        save(&source, start, end, "mp4", |out| {
                            frames(out, until.saturating_sub(from), fps, None, |i| {
                                let path = files.get(from + i).ok_or("序列帧缺失")?;
                                crate::render::decode_raster(path)
                                    .map(|v| v.to_rgba8())
                                    .map_err(|e| e.to_string())
                            })
                        })
                    } else {
                        save(&source, start, end, "gif", |out| {
                            let clip = preview::decode(&source, &AtomicBool::new(false))
                                .map_err(|e| e.to_string())?;
                            let file = std::fs::File::create_new(out).map_err(|e| e.to_string())?;
                            let mut enc = image::codecs::gif::GifEncoder::new(file);
                            enc.set_repeat(image::codecs::gif::Repeat::Infinite)
                                .map_err(|e| e.to_string())?;
                            for i in from..until {
                                let mut pixels = clip.frames.get(i).ok_or("动图帧缺失")?.clone();
                                for p in pixels.pixels_mut() {
                                    p.0.swap(0, 2);
                                }
                                let prev = if i == 0 {
                                    0.
                                } else {
                                    ends[i - 1].as_secs_f64()
                                };
                                let ms = ((ends[i].as_secs_f64().min(end) - prev.max(start))
                                    * 1000.)
                                    .round()
                                    .max(10.) as u32;
                                enc.encode_frame(image::Frame::from_parts(
                                    pixels,
                                    0,
                                    0,
                                    image::Delay::from_numer_denom_ms(ms, 1),
                                ))
                                .map_err(|e| e.to_string())?;
                            }
                            Ok(())
                        })
                    }
                };
                let _ = tx.send(result);
            });
        }
        if let Some(m)=&mut self.model {
            if m.cutting {m.loop_range=None; m.cutting=false;}
        } else if self.cutting {self.play_range=None; self.cutting=false;}
        self.frame_job = Some(FrameSaveJob { rx });
        self.toast = Some(("正在截取片段…".into(), Instant::now()));
    }
}
