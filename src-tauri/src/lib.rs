use std::process::{Command, Stdio};
use std::io::{BufRead, BufReader};
use std::path::Path;
use tauri::{Manager, Emitter};

/// Escape a path for use in FFmpeg filter expressions.
/// On Windows, backslashes and colons need special escaping.
fn escape_path_for_ffmpeg_filter(path: &str) -> String {
    // FFmpeg filter syntax uses : as option separator, so colons in paths must be escaped.
    // The escaping requires \\: (backslash-backslash-colon) to produce a literal colon.
    // We also convert backslashes to forward slashes (FFmpeg accepts this on Windows).
    path.replace("\\", "/")  // Convert to forward slashes (works on Windows FFmpeg)
        .replace(":", "\\\\:")  // Escape colons with double backslash (C: becomes C\\:)
}

#[tauri::command]
async fn render_video(
    app: tauri::AppHandle,
    project_folder: String,
    output_dir: String,
    filename: String
) -> Result<String, String> {
    // Build the output path
    let output_path = Path::new(&output_dir).join(&filename);

    // Read project configuration
    let config_path = Path::new(&project_folder).join("project.json");
    let config_content = std::fs::read_to_string(&config_path)
        .map_err(|e| format!("Failed to read project.json: {}", e))?;

    let config: serde_json::Value = serde_json::from_str(&config_content)
        .map_err(|e| format!("Failed to parse project.json: {}", e))?;

    // Get file paths from config
    let video_file = config["videoFile"].as_str()
        .ok_or("Missing videoFile in config")?;
    let audio_file = config["audioFile"].as_str()
        .ok_or("Missing audioFile in config")?;
    let subtitle_file = config["subtitleFile"].as_str()
        .ok_or("Missing subtitleFile in config")?;

    // Check if intro video exists
    let has_intro = config["hasIntro"].as_bool().unwrap_or(false);
    let intro_file = if has_intro {
        config["introFile"].as_str().map(|s| s.to_string())
    } else {
        None
    };

    // Check if overlay image exists
    let has_overlay = config["hasOverlay"].as_bool().unwrap_or(false);
    let overlay_file = if has_overlay {
        config["overlayFile"].as_str().map(|s| s.to_string())
    } else {
        None
    };

    // Watermarks: new array format (up to two, freely positioned, with
    // precomputed pixel placement from Kateb); falls back to the legacy
    // single-watermark fields for old project exports
    let has_watermark = config["hasWatermark"].as_bool().unwrap_or(false);
    // (file, scaled_width, scaled_height, x, y, opacity)
    let mut watermark_specs: Vec<(String, u64, u64, i64, i64, f64)> = Vec::new();
    if has_watermark {
        if let Some(arr) = config["watermarks"].as_array() {
            for wm in arr {
                if let Some(f) = wm["file"].as_str() {
                    watermark_specs.push((
                        f.to_string(),
                        wm["scaledWidth"].as_u64().unwrap_or(450),
                        wm["scaledHeight"].as_u64().unwrap_or(450),
                        wm["x"].as_i64().unwrap_or(735),
                        wm["y"].as_i64().unwrap_or(30),
                        wm["opacity"].as_f64().unwrap_or(1.0),
                    ));
                }
            }
        }
        if watermark_specs.is_empty() {
            if let Some(f) = config["watermarkFile"].as_str() {
                let w = config["watermarkWidth"].as_u64().unwrap_or(225);
                let h = config["watermarkHeight"].as_u64().unwrap_or(225);
                let s = config["watermarkScale"].as_u64().unwrap_or(1);
                let sw = w * s;
                let sh = h * s;
                watermark_specs.push((f.to_string(), sw, sh, (1920 - sw as i64) / 2, 30, 1.0));
            }
        }
    }

    // Build full paths
    let video_path = Path::new(&project_folder).join(video_file);
    let audio_path = Path::new(&project_folder).join(audio_file);
    let subtitle_path = Path::new(&project_folder).join(subtitle_file);
    let intro_path = intro_file.as_ref().map(|f| Path::new(&project_folder).join(f));
    let overlay_path = overlay_file.as_ref().map(|f| Path::new(&project_folder).join(f));
    let watermark_paths: Vec<std::path::PathBuf> = watermark_specs
        .iter()
        .map(|(f, _, _, _, _, _)| Path::new(&project_folder).join(f))
        .collect();

    // Check if video needs looping
    let video_looping = config.get("videoLooping");
    let needs_looping = video_looping
        .and_then(|v| v.get("needsLooping"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let loop_count = video_looping
        .and_then(|v| v.get("loopCount"))
        .and_then(|v| v.as_u64())
        .unwrap_or(1) as usize;

    // Get FFmpeg path (bundled with app)
    let ffmpeg_name = if cfg!(target_os = "windows") { "ffmpeg.exe" } else { "ffmpeg" };
    let ffmpeg_path = app.path()
        .resource_dir()
        .map_err(|e| format!("Failed to get resource dir: {}", e))?
        .join("resources")
        .join(ffmpeg_name);

    // Log the FFmpeg path being used for debugging
    let _ = app.emit("ffmpeg-log", format!("Using FFmpeg at: {}", ffmpeg_path.display()));

    // Verify FFmpeg exists
    if !ffmpeg_path.exists() {
        let _ = app.emit("ffmpeg-log", format!("ERROR: FFmpeg not found at: {}", ffmpeg_path.display()));
        return Err(format!("FFmpeg not found at: {}. Please ensure the application was installed correctly.", ffmpeg_path.display()));
    }
    let _ = app.emit("ffmpeg-log", "FFmpeg binary found ✓".to_string());

    // Get audio duration using ffprobe (estimate total duration)
    let duration_secs = get_audio_duration(&ffmpeg_path, &audio_path).unwrap_or(60.0);

    // If video needs looping, create a looped version first
    let actual_video_path = if needs_looping && loop_count > 1 {
        let _ = app.emit("ffmpeg-log", format!("📹 Video needs looping: {} times", loop_count));

        // Create a concat file for looping
        let loop_concat_path = Path::new(&project_folder).join("loop_concat.txt");
        let loop_content: String = (0..loop_count)
            .map(|_| format!("file '{}'", video_path.to_str().unwrap()))
            .collect::<Vec<_>>()
            .join("\n");

        std::fs::write(&loop_concat_path, &loop_content)
            .map_err(|e| format!("Failed to create loop concat list: {}", e))?;

        let looped_video_path = Path::new(&project_folder).join("looped_video.mp4");

        let loop_args = vec![
            "-y".to_string(),
            "-f".to_string(), "concat".to_string(),
            "-safe".to_string(), "0".to_string(),
            "-i".to_string(), loop_concat_path.to_str().unwrap().to_string(),
            "-c".to_string(), "copy".to_string(),
            looped_video_path.to_str().unwrap().to_string()
        ];

        let _ = app.emit("ffmpeg-log", format!("Creating looped video with {} iterations...", loop_count));
        let _ = app.emit("render-progress", 1.0);

        let mut cmd = Command::new(&ffmpeg_path);
        cmd.args(&loop_args);
        cmd.stderr(Stdio::piped());

        let mut child = cmd.spawn()
            .map_err(|e| format!("Failed to start FFmpeg for looping: {}", e))?;

        // Read stderr
        if let Some(stderr) = child.stderr.take() {
            let reader = BufReader::new(stderr);
            let app_handle = app.clone();

            std::thread::spawn(move || {
                for line in reader.lines() {
                    if let Ok(line) = line {
                        let _ = app_handle.emit("ffmpeg-log", format!("Loop: {}", line));
                    }
                }
            });
        }

        let status = child.wait()
            .map_err(|e| format!("Failed to loop video: {}", e))?;

        // Clean up concat file
        let _ = std::fs::remove_file(&loop_concat_path);

        if !status.success() {
            return Err("Failed to create looped video".to_string());
        }

        let _ = app.emit("ffmpeg-log", "✅ Looped video created successfully".to_string());
        let _ = app.emit("render-progress", 5.0);

        looped_video_path
    } else {
        video_path.clone()
    };

    // Build the video filter with fonts directory
    // If overlay or watermark exists, use filter_complex: overlay -> subtitles -> watermark
    // Otherwise, just use ASS filter
    // Old Madina Mushaf styles (Kateb, 2026-12-31): project.json "mushafVideoHalf" = "left" | "right" puts the
    // video's centre half on that side of the frame, the other half a plain colour (the page is drawn there by
    // the ASS) - the same filter as the cloud burners, after the overlay
    let mushaf_half_filter: Option<String> = match config["mushafVideoHalf"].as_str() {
        Some("left") => Some("crop=2*trunc(iw/4):ih:2*trunc(iw/8):0,pad=iw*2:ih:0:0:color=0x102521".to_string()),
        Some("right") => Some("crop=2*trunc(iw/4):ih:2*trunc(iw/8):0,pad=iw*2:ih:iw:0:color=0x102521".to_string()),
        _ => None,
    };
    let uses_filter_complex = (has_overlay && overlay_path.is_some()) || !watermark_paths.is_empty() || mushaf_half_filter.is_some();

    // If intro exists, we need to: 1) burn subtitles on main video, 2) concat intro + main
    if has_intro && intro_path.is_some() {
        let intro_path = intro_path.unwrap();

        // Step 1: Burn subtitles on main video to temp file
        let temp_main_path = output_path.parent().unwrap().join("temp_main_with_subs.mp4");

        let mut burn_args = vec![
            "-y".to_string(),
            "-i".to_string(), actual_video_path.to_str().unwrap().to_string(),
            "-i".to_string(), audio_path.to_str().unwrap().to_string(),
        ];

        // Add overlay and watermark inputs if needed, track indices
        let mut current_index = 2; // 0=video, 1=audio
        let overlay_index = if has_overlay && overlay_path.is_some() {
            burn_args.push("-i".to_string());
            burn_args.push(overlay_path.as_ref().unwrap().to_str().unwrap().to_string());
            let idx = current_index;
            current_index += 1;
            Some(idx)
        } else {
            None
        };

        let mut watermark_indices: Vec<usize> = Vec::new();
        for wm_path in &watermark_paths {
            burn_args.push("-i".to_string());
            burn_args.push(wm_path.to_str().unwrap().to_string());
            watermark_indices.push(current_index);
            current_index += 1;
        }

        // Escape paths for FFmpeg filter syntax (Windows paths need special handling)
        let escaped_subtitle = escape_path_for_ffmpeg_filter(subtitle_path.to_str().unwrap());
        let escaped_fontsdir = escape_path_for_ffmpeg_filter(&project_folder);

        // Build filter chain: overlay -> subtitles -> watermark
        if uses_filter_complex {
            let mut filter_parts = Vec::new();
            let mut current_label = "0:v".to_string();

            // 1. Apply overlay if present
            if let Some(idx) = overlay_index {
                filter_parts.push(format!("[{}][{}:v]overlay=0:0[with_overlay]", current_label, idx));
                current_label = "with_overlay".to_string();
            }

            // 1b. Old Madina Mushaf styles: the video on its half
            if let Some(f) = &mushaf_half_filter {
                filter_parts.push(format!("[{}]{}[mushaf_half]", current_label, f));
                current_label = "mushaf_half".to_string();
            }

            // 2. Apply subtitles
            filter_parts.push(format!("[{}]ass={}:fontsdir={}[with_subs]", current_label, escaped_subtitle, escaped_fontsdir));
            current_label = "with_subs".to_string();

            // 3. Apply watermarks if present - position/scale/opacity precomputed
            // by Kateb's canvas positioning UI (same math as the in-browser burn)
            if !watermark_indices.is_empty() {
                for (k, idx) in watermark_indices.iter().enumerate() {
                    let (_, sw, sh, x, y, op) = &watermark_specs[k];
                    let op_filter = if *op < 1.0 {
                        format!(",format=rgba,colorchannelmixer=aa={:.3}", op)
                    } else {
                        String::new()
                    };
                    let lbl = format!("wm{}", k);
                    let out_lbl = if k == watermark_indices.len() - 1 {
                        "final".to_string()
                    } else {
                        format!("wmo{}", k)
                    };
                    filter_parts.push(format!("[{}:v]scale={}:{}{}[{}]", idx, sw, sh, op_filter, lbl));
                    filter_parts.push(format!("[{}][{}]overlay=x={}:y={}[{}]", current_label, lbl, x, y, out_lbl));
                    current_label = out_lbl;
                }
            } else {
                // Rename to final
                filter_parts.push(format!("[{}]copy[final]", current_label));
            }

            let filter_complex = filter_parts.join(";");
            burn_args.push("-filter_complex".to_string());
            burn_args.push(filter_complex);
            burn_args.push("-map".to_string());
            burn_args.push("[final]".to_string());
            burn_args.push("-map".to_string());
            burn_args.push("1:a:0".to_string());
        } else {
            // Just ASS filter
            let ass_filter = format!(
                "ass={}:fontsdir={}",
                escaped_subtitle,
                escaped_fontsdir
            );
            burn_args.push("-vf".to_string());
            burn_args.push(ass_filter);
            burn_args.push("-map".to_string());
            burn_args.push("0:v:0".to_string());
            burn_args.push("-map".to_string());
            burn_args.push("1:a:0".to_string());
        }

        burn_args.extend(vec![
            "-c:v".to_string(), "libx264".to_string(),
            "-preset".to_string(), "fast".to_string(),
            "-crf".to_string(), "28".to_string(),
            "-c:a".to_string(), "aac".to_string(),
            "-b:a".to_string(), "192k".to_string(),
            "-progress".to_string(), "pipe:1".to_string(),
            temp_main_path.to_str().unwrap().to_string()
        ]);

        let full_command = format!("ffmpeg {} (Step 1/2: Burning subtitles)", burn_args.join(" "));
        let _ = app.emit("ffmpeg-command", full_command);

        // Run step 1 with progress tracking (0-50%)
        let mut cmd = Command::new(&ffmpeg_path);
        cmd.args(&burn_args);
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());

        let mut child = cmd.spawn()
            .map_err(|e| format!("Failed to start FFmpeg step 1: {}", e))?;

        // Read progress from stdout for step 1
        if let Some(stdout) = child.stdout.take() {
            let reader = BufReader::new(stdout);
            let app_handle = app.clone();
            let total_duration_us = duration_secs * 1_000_000.0;

            std::thread::spawn(move || {
                for line in reader.lines() {
                    if let Ok(line) = line {
                        if line.starts_with("out_time_us=") {
                            if let Ok(time) = line.replace("out_time_us=", "").parse::<f64>() {
                                // Map to 5-95% for step 1
                                let progress = 5.0 + (time / total_duration_us * 90.0).min(90.0);
                                let _ = app_handle.emit("render-progress", progress);
                            }
                        }
                    }
                }
            });
        }

        // Also read stderr to capture any errors
        if let Some(stderr) = child.stderr.take() {
            let reader = BufReader::new(stderr);
            let app_handle = app.clone();

            std::thread::spawn(move || {
                for line in reader.lines() {
                    if let Ok(line) = line {
                        let _ = app_handle.emit("ffmpeg-log", format!("Step1: {}", line));
                    }
                }
            });
        }

        let status = child.wait()
            .map_err(|e| format!("Failed to burn subtitles: {}", e))?;

        if !status.success() {
            return Err("Failed to burn subtitles on main video".to_string());
        }

        let _ = app.emit("render-progress", 95.0);

        // Step 2: Concatenate intro + main with subtitles
        // Create concat list file
        let concat_list_path = output_path.parent().unwrap().join("concat_list.txt");
        let concat_content = format!(
            "file '{}'\nfile '{}'",
            intro_path.to_str().unwrap(),
            temp_main_path.to_str().unwrap()
        );
        std::fs::write(&concat_list_path, concat_content)
            .map_err(|e| format!("Failed to create concat list: {}", e))?;

        // Get intro duration for progress calculation
        let intro_duration = get_audio_duration(&ffmpeg_path, &intro_path).unwrap_or(5.0);
        let total_concat_duration = intro_duration + duration_secs;

        let concat_args = vec![
            "-y".to_string(),
            "-f".to_string(), "concat".to_string(),
            "-safe".to_string(), "0".to_string(),
            "-i".to_string(), concat_list_path.to_str().unwrap().to_string(),
            "-c".to_string(), "copy".to_string(),
            "-progress".to_string(), "pipe:1".to_string(),
            output_path.to_str().unwrap().to_string()
        ];

        let full_command = format!("ffmpeg {} (Step 2/2: Concatenating)", concat_args.join(" "));
        let _ = app.emit("ffmpeg-command", full_command);

        // Run step 2 with progress tracking (50-100%)
        let mut cmd = Command::new(&ffmpeg_path);
        cmd.args(&concat_args);
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());

        let mut child = cmd.spawn()
            .map_err(|e| format!("Failed to start FFmpeg step 2: {}", e))?;

        // Read progress from stdout for step 2
        if let Some(stdout) = child.stdout.take() {
            let reader = BufReader::new(stdout);
            let app_handle = app.clone();
            let total_duration_us = total_concat_duration * 1_000_000.0;

            std::thread::spawn(move || {
                for line in reader.lines() {
                    if let Ok(line) = line {
                        if line.starts_with("out_time_us=") {
                            if let Ok(time) = line.replace("out_time_us=", "").parse::<f64>() {
                                // Map to 95-100% for step 2
                                let progress = 95.0 + (time / total_duration_us * 5.0).min(5.0);
                                let _ = app_handle.emit("render-progress", progress);
                            }
                        }
                    }
                }
            });
        }

        // Also read stderr to capture any errors
        if let Some(stderr) = child.stderr.take() {
            let reader = BufReader::new(stderr);
            let app_handle = app.clone();

            std::thread::spawn(move || {
                for line in reader.lines() {
                    if let Ok(line) = line {
                        let _ = app_handle.emit("ffmpeg-log", format!("Step2: {}", line));
                    }
                }
            });
        }

        let status = child.wait()
            .map_err(|e| format!("Failed to concatenate videos: {}", e))?;

        // Clean up temp files
        let _ = std::fs::remove_file(&temp_main_path);
        let _ = std::fs::remove_file(&concat_list_path);
        // Clean up looped video if it was created
        if needs_looping && loop_count > 1 {
            let looped_video_path = Path::new(&project_folder).join("looped_video.mp4");
            let _ = std::fs::remove_file(&looped_video_path);
        }

        if status.success() {
            let _ = app.emit("render-progress", 100.0);
            Ok(format!("Video with intro saved to: {}", output_path.display()))
        } else {
            Err("FFmpeg concatenation failed".to_string())
        }
    } else {
        // No intro, just burn subtitles directly
        let mut ffmpeg_args = vec![
            "-y".to_string(),
            "-i".to_string(), actual_video_path.to_str().unwrap().to_string(),
            "-i".to_string(), audio_path.to_str().unwrap().to_string(),
        ];

        // Add overlay and watermark inputs if needed, track indices
        let mut current_index = 2; // 0=video, 1=audio
        let overlay_index = if has_overlay && overlay_path.is_some() {
            ffmpeg_args.push("-i".to_string());
            ffmpeg_args.push(overlay_path.as_ref().unwrap().to_str().unwrap().to_string());
            let idx = current_index;
            current_index += 1;
            Some(idx)
        } else {
            None
        };

        let mut watermark_indices: Vec<usize> = Vec::new();
        for wm_path in &watermark_paths {
            ffmpeg_args.push("-i".to_string());
            ffmpeg_args.push(wm_path.to_str().unwrap().to_string());
            watermark_indices.push(current_index);
            current_index += 1;
        }

        // Escape paths for FFmpeg filter syntax (Windows paths need special handling)
        let escaped_subtitle = escape_path_for_ffmpeg_filter(subtitle_path.to_str().unwrap());
        let escaped_fontsdir = escape_path_for_ffmpeg_filter(&project_folder);

        // Build filter chain: overlay -> subtitles -> watermark
        if uses_filter_complex {
            let mut filter_parts = Vec::new();
            let mut current_label = "0:v".to_string();

            // 1. Apply overlay if present
            if let Some(idx) = overlay_index {
                filter_parts.push(format!("[{}][{}:v]overlay=0:0[with_overlay]", current_label, idx));
                current_label = "with_overlay".to_string();
            }

            // 1b. Old Madina Mushaf styles: the video on its half
            if let Some(f) = &mushaf_half_filter {
                filter_parts.push(format!("[{}]{}[mushaf_half]", current_label, f));
                current_label = "mushaf_half".to_string();
            }

            // 2. Apply subtitles
            filter_parts.push(format!("[{}]ass={}:fontsdir={}[with_subs]", current_label, escaped_subtitle, escaped_fontsdir));
            current_label = "with_subs".to_string();

            // 3. Apply watermarks if present - position/scale/opacity precomputed
            // by Kateb's canvas positioning UI (same math as the in-browser burn)
            if !watermark_indices.is_empty() {
                for (k, idx) in watermark_indices.iter().enumerate() {
                    let (_, sw, sh, x, y, op) = &watermark_specs[k];
                    let op_filter = if *op < 1.0 {
                        format!(",format=rgba,colorchannelmixer=aa={:.3}", op)
                    } else {
                        String::new()
                    };
                    let lbl = format!("wm{}", k);
                    let out_lbl = if k == watermark_indices.len() - 1 {
                        "final".to_string()
                    } else {
                        format!("wmo{}", k)
                    };
                    filter_parts.push(format!("[{}:v]scale={}:{}{}[{}]", idx, sw, sh, op_filter, lbl));
                    filter_parts.push(format!("[{}][{}]overlay=x={}:y={}[{}]", current_label, lbl, x, y, out_lbl));
                    current_label = out_lbl;
                }
            } else {
                // Rename to final
                filter_parts.push(format!("[{}]copy[final]", current_label));
            }

            let filter_complex = filter_parts.join(";");
            ffmpeg_args.push("-filter_complex".to_string());
            ffmpeg_args.push(filter_complex);
            ffmpeg_args.push("-map".to_string());
            ffmpeg_args.push("[final]".to_string());
            ffmpeg_args.push("-map".to_string());
            ffmpeg_args.push("1:a:0".to_string());
        } else {
            // Just ASS filter
            let ass_filter = format!(
                "ass={}:fontsdir={}",
                escaped_subtitle,
                escaped_fontsdir
            );
            ffmpeg_args.push("-vf".to_string());
            ffmpeg_args.push(ass_filter);
            ffmpeg_args.push("-map".to_string());
            ffmpeg_args.push("0:v:0".to_string());
            ffmpeg_args.push("-map".to_string());
            ffmpeg_args.push("1:a:0".to_string());
        }

        ffmpeg_args.extend(vec![
            "-c:v".to_string(), "libx264".to_string(),
            "-preset".to_string(), "fast".to_string(),
            "-crf".to_string(), "28".to_string(),
            "-c:a".to_string(), "aac".to_string(),
            "-b:a".to_string(), "192k".to_string(),
            "-progress".to_string(), "pipe:1".to_string(),
            output_path.to_str().unwrap().to_string()
        ]);

        let full_command = format!("ffmpeg {}", ffmpeg_args.join(" "));
        let _ = app.emit("ffmpeg-command", full_command);

        let mut cmd = Command::new(&ffmpeg_path);
        cmd.args(&ffmpeg_args);
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());

        let mut child = cmd.spawn()
            .map_err(|e| format!("Failed to start FFmpeg: {}", e))?;

        // Read progress from stdout
        if let Some(stdout) = child.stdout.take() {
            let reader = BufReader::new(stdout);
            let app_handle = app.clone();
            let total_duration_us = duration_secs * 1_000_000.0;

            std::thread::spawn(move || {
                for line in reader.lines() {
                    if let Ok(line) = line {
                        if line.starts_with("out_time_us=") {
                            if let Ok(time) = line.replace("out_time_us=", "").parse::<f64>() {
                                let progress = (time / total_duration_us * 100.0).min(99.0);
                                let _ = app_handle.emit("render-progress", progress);
                            }
                        }
                    }
                }
            });
        }

        // Also read stderr to capture any errors
        if let Some(stderr) = child.stderr.take() {
            let reader = BufReader::new(stderr);
            let app_handle = app.clone();

            std::thread::spawn(move || {
                for line in reader.lines() {
                    if let Ok(line) = line {
                        let _ = app_handle.emit("ffmpeg-log", line);
                    }
                }
            });
        }

        let status = child.wait()
            .map_err(|e| format!("FFmpeg process error: {}", e))?;

        // Clean up looped video if it was created
        if needs_looping && loop_count > 1 {
            let looped_video_path = Path::new(&project_folder).join("looped_video.mp4");
            let _ = std::fs::remove_file(&looped_video_path);
        }

        if status.success() {
            let _ = app.emit("render-progress", 100.0);
            Ok(format!("Video saved to: {}", output_path.display()))
        } else {
            Err("FFmpeg encoding failed".to_string())
        }
    }
}

// Get media duration using ffmpeg (works with both audio and video files)
fn get_audio_duration(ffmpeg_path: &Path, media_path: &Path) -> Option<f64> {
    let output = Command::new(ffmpeg_path)
        .args([
            "-i", media_path.to_str()?,
            "-f", "null",
            "-"
        ])
        .stderr(Stdio::piped())
        .output()
        .ok()?;

    let stderr = String::from_utf8_lossy(&output.stderr);

    // Parse duration from FFmpeg output: "Duration: 00:01:23.45"
    for line in stderr.lines() {
        if line.contains("Duration:") {
            if let Some(duration_str) = line.split("Duration:").nth(1) {
                if let Some(time_str) = duration_str.split(',').next() {
                    let time_str = time_str.trim();
                    let parts: Vec<&str> = time_str.split(':').collect();
                    if parts.len() == 3 {
                        let hours: f64 = parts[0].parse().ok()?;
                        let minutes: f64 = parts[1].parse().ok()?;
                        let seconds: f64 = parts[2].parse().ok()?;
                        return Some(hours * 3600.0 + minutes * 60.0 + seconds);
                    }
                }
            }
        }
    }
    None
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_deep_link::init())
        .setup(|app| {
            if cfg!(debug_assertions) {
                app.handle().plugin(
                    tauri_plugin_log::Builder::default()
                        .level(log::LevelFilter::Info)
                        .build(),
                )?;
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![render_video])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
