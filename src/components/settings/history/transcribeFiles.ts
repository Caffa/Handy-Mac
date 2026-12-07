import { open } from "@tauri-apps/plugin-dialog";
import { create } from "zustand";
import { toast } from "sonner";
import i18n from "@/i18n";
import { commands } from "@/bindings";

// What the file picker offers. Dropped files of any type are still tried.
// No ogg/oga/opus/webm: they're mostly Opus (voice notes), which can't be
// decoded yet, though Vorbis .ogg works if dropped.
const MEDIA_EXTENSIONS = [
  "mp3",
  "m4a",
  "aac",
  "wav",
  "flac",
  "aif",
  "aiff",
  "mp4",
  "m4v",
  "mov",
];

const fileName = (path: string) => path.split(/[\\/]/).pop() || path;

export interface FileRead {
  id: number;
  name: string;
}

// Files being read before they're added to History, newest first. A long
// file takes a while to read, and History shows these in the meantime.
export const useFileReadsStore = create<{ reads: FileRead[] }>()(() => ({
  reads: [],
}));

let nextReadId = 0;

// Adds each file to History and queues it to be transcribed. Resolves to
// how many were added.
export const transcribeFiles = async (paths: string[]): Promise<number> => {
  const reads = paths.map((path) => ({
    id: nextReadId++,
    name: fileName(path),
  }));
  // Reversed: each file lands in History above the one before it.
  useFileReadsStore.setState((state) => ({
    reads: [...[...reads].reverse(), ...state.reads],
  }));
  let added = 0;
  for (const [index, path] of paths.entries()) {
    // Its audio is read in full before it appears in History.
    const result = await commands.transcribeFile(path).finally(() => {
      useFileReadsStore.setState((state) => ({
        reads: state.reads.filter((read) => read.id !== reads[index].id),
      }));
    });
    if (result.status === "ok") {
      added += 1;
    } else {
      console.error(`Failed to transcribe ${path}:`, result.error);
      // Fork note: upstream switched to the notices framework (notify,
      // keyed by file) in P7's follow-up; until that lands, one toast per
      // bad file. Revisit when porting b99b9af2.
      toast.error(
        i18n.t("settings.history.fileUnsupported", { name: fileName(path) }),
      );
    }
  }
  return added;
};

// Asks for files to transcribe. Resolves to false if nothing was picked.
export const pickAndTranscribeFiles = async (): Promise<boolean> => {
  const selected = await open({
    multiple: true,
    directory: false,
    filters: [
      {
        name: i18n.t("settings.history.mediaFiles"),
        extensions: MEDIA_EXTENSIONS,
      },
    ],
  });
  if (!selected) return false;
  await transcribeFiles(Array.isArray(selected) ? selected : [selected]);
  return true;
};
